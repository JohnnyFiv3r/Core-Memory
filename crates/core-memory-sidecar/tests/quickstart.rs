//! Runs the `core-memory` binary on the quickstart example, against a real
//! PostgreSQL database.

#![cfg(feature = "postgres-tests")]
#![allow(clippy::unwrap_used)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use core_memory_store_postgres::testing::TestDb;
use serde_json::{Value, json};

fn example_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/quickstart")
}

/// The example in a scratch folder, and a database with no schema yet.
struct Quickstart {
    dir: tempfile::TempDir,
    db: TestDb,
}

impl Quickstart {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for file in ["core-memory.toml", "events.jsonl"] {
            std::fs::copy(example_dir().join(file), dir.path().join(file)).unwrap();
        }
        Self {
            dir,
            db: TestDb::create_empty(),
        }
    }

    /// Migrated, with scope `acme` enrolled in workspace `demo`.
    fn ready() -> Self {
        let q = Self::new();
        q.ok(&["migrate"]);
        q.ok(&["scope", "add", "acme", "--workspace", "demo"]);
        q
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_core-memory"))
            .args(args)
            .current_dir(self.dir.path())
            .env("CORE_MEMORY_DATABASE_URL", &self.db.url)
            .output()
            .unwrap()
    }

    /// Runs a command that must succeed and returns its JSON lines.
    fn ok(&self, args: &[&str]) -> Vec<Value> {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        lines(&output)
    }
}

fn lines(output: &Output) -> Vec<Value> {
    String::from_utf8(output.stdout.clone())
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn the_quickstart_stores_once_and_replays_after() {
    let q = Quickstart::new();
    assert_eq!(
        q.ok(&["migrate"])[0]["schema_version"],
        core_memory_store_postgres::SCHEMA_VERSION
    );
    assert_eq!(
        q.ok(&["scope", "add", "acme", "--workspace", "demo"])[0]["result"],
        "enrolled"
    );

    let outcomes = q.ok(&["ingest", "--input", "events.jsonl"]);
    assert_eq!(outcomes.len(), 4);
    assert!(
        outcomes
            .iter()
            .all(|o| o["result"]["outcome"] == "accepted"),
        "{outcomes:?}"
    );

    let records = q.ok(&["export"]);
    let events: Vec<_> = records
        .iter()
        .filter(|r| r["record_kind"] == "event")
        .collect();
    let chunks: Vec<_> = records
        .iter()
        .filter(|r| r["record_kind"] == "chunk")
        .collect();
    assert_eq!(events.len(), 4);
    assert!(chunks.len() >= 4);
    assert!(
        records
            .iter()
            .all(|r| r["contract"] == "core_memory.record.v2" && r["scope"] == "acme")
    );
    let crm = events
        .iter()
        .find(|r| r["source_system"] == "salesforce")
        .unwrap();
    assert_eq!(crm["workspace"], "demo");
    assert_eq!(crm["structure"]["record"]["action"], "closed_won");
    let crm_chunk = chunks
        .iter()
        .find(|c| c["event_id"] == crm["event_id"])
        .unwrap();
    assert_eq!(
        crm_chunk["text"],
        r#"{"Amount":48000,"Id":"006Ak000002XyZa","Name":"Northwind renewal","StageName":"Closed Won"}"#
    );
    // Every chunk belongs to an exported event, and each event's chunks
    // rebuild its length.
    for event in &events {
        let own: Vec<_> = chunks
            .iter()
            .filter(|c| c["event_id"] == event["event_id"])
            .collect();
        assert_eq!(own.len() as u64, event["chunk_count"].as_u64().unwrap());
    }

    let again = q.ok(&["ingest", "--input", "events.jsonl"]);
    assert!(again.iter().all(|o| o["result"]["outcome"] == "replay"));
    assert_eq!(
        q.ok(&["export"]).len(),
        records.len(),
        "replays store nothing"
    );

    // Events carry their workspace's change number, which is where an
    // export can be resumed.
    let seqs: Vec<u64> = events.iter().map(|e| e["seq"].as_u64().unwrap()).collect();
    assert!(seqs.windows(2).all(|pair| pair[0] < pair[1]), "{seqs:?}");
    let after = seqs[1].to_string();
    let rest = q.ok(&["export", "--workspace", "demo", "--after", &after]);
    assert_eq!(
        rest.iter().filter(|r| r["record_kind"] == "event").count(),
        2
    );
    assert_eq!(
        q.ok(&["export", "--scope", "acme", "--after", &after])
            .len(),
        rest.len()
    );
    for (args, problem) in [
        (&["export", "--after", "1"][..], "--workspace or --scope"),
        (&["export", "--scope", "elsewhere"], "not enrolled"),
        (
            &["export", "--scope", "acme", "--workspace", "other"],
            "not `other`",
        ),
    ] {
        let refused = q.run(args);
        assert!(!refused.status.success(), "{args:?}");
        assert!(
            stderr(&refused).contains(problem),
            "{args:?}: {}",
            stderr(&refused)
        );
    }
    assert_eq!(q.ok(&["export", "--workspace", "nowhere"]).len(), 0);

    let scopes = q.ok(&["scope", "list"]);
    assert_eq!(scopes.len(), 1);
    assert_eq!(scopes[0]["scope"], "acme");
    assert_eq!(scopes[0]["live_events"], 4);
}

#[test]
fn select_runs_a_query_of_the_callers_own() {
    let q = Quickstart::ready();
    q.ok(&["ingest", "--input", "events.jsonl"]);
    let sql = "SELECT s.source, s.text FROM memory_search('Northwind renewal', 1) AS m \
               JOIN statements AS s USING (statement_id)";
    let answer = &q.ok(&["select", sql, "--scope", "acme"])[0];
    assert_eq!(answer["columns"], json!(["source", "text"]));
    assert_eq!(answer["rows"][0][0], "salesforce/prod");
    assert_eq!(answer["searches"][0]["found"], "matched");

    // As text, and from standard input, where a shell's own quotes are no
    // trouble. What is logged holds neither the query nor its rows.
    let mut child = Command::new(env!("CARGO_BIN_EXE_core-memory"))
        .args(["select", "--text", "-"])
        .current_dir(q.dir.path())
        .env("CORE_MEMORY_DATABASE_URL", &q.db.url)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(sql.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let text = String::from_utf8(output.stdout.clone()).unwrap();
    assert!(
        text.starts_with("1 row. Each is [source, text].\n"),
        "{text}"
    );
    assert!(text.contains("[\"salesforce/prod\","), "{text}");
    let logged = stderr(&output);
    assert!(logged.contains("\"selected\""), "{logged}");
    assert!(
        !logged.contains("Northwind") && !logged.contains("SELECT"),
        "{logged}"
    );

    // The help holds what an agent needs to write one.
    let help = String::from_utf8(q.run(&["select", "--help"]).stdout).unwrap();
    for part in ["ended_known_at", "outward", "memory_search('launch date')"] {
        assert!(help.contains(part), "{part}");
    }

    for (args, problem) in [
        (
            &["select", "DROP TABLE statements"][..],
            "only a SELECT is run",
        ),
        (
            &["select", "SELECT txt FROM statements"],
            "\"txt\" does not exist",
        ),
        (
            &["select", "SELECT 1", "--scope", "elsewhere"],
            "not enrolled",
        ),
        (
            &["select", "SELECT 1", "--max-chars", "999"],
            "max_chars must be",
        ),
    ] {
        let refused = q.run(args);
        assert_eq!(refused.status.code(), Some(1), "{args:?}");
        assert!(
            stderr(&refused).contains(problem),
            "{args:?}: {}",
            stderr(&refused)
        );
    }
}

/// A question in a query is asked of a configured model, once the scope
/// allows it, and a query that asks none needs neither its key nor a model.
#[test]
fn select_asks_a_model_a_question_of_statements() {
    let model = StandIn::start();
    let q = Quickstart::ready();
    q.ok(&["ingest", "--input", "events.jsonl"]);
    let sql = "SELECT s.source FROM statements AS s
                WHERE s.kind = 'chunk' AND sem_match(s.statement_id, 'Is it about renewing?')";
    let refused = |problem: &str| {
        let output = q.run(&["select", sql]);
        assert_eq!(output.status.code(), Some(1));
        let said = stderr(&output);
        assert!(said.contains(problem), "{said}");
        said
    };
    refused("no model is set up");

    let binding = |key: &str| {
        format!(
            "\n[matcher]\nbinding = \"local\"\n{}{key}[binding.budget]\nmax_requests_per_day = 50\nmax_tokens_per_day = 1000000\n",
            model.binding()
        )
    };
    let config = q.dir.path().join("core-memory.toml");
    let plain = std::fs::read_to_string(&config).unwrap();
    q.configure(&binding("api_key_env = \"CORE_MEMORY_TEST_NO_SUCH_KEY\"\n"));
    refused("CORE_MEMORY_TEST_NO_SUCH_KEY");
    q.ok(&["select", "SELECT count(*) FROM statements"]);
    std::fs::write(&config, plain).unwrap();

    q.configure(&binding(""));
    let checked = q.ok(&["check"]);
    let matcher = &checked
        .iter()
        .find(|line| line["matcher"].is_object())
        .unwrap()["matcher"];
    assert_eq!(
        (&matcher["binding"], &matcher["max_statements"]),
        (&json!("local"), &json!(200))
    );
    assert_eq!(matcher["destination"], model.addr.to_string());
    refused("do not allow the matcher's model");
    assert!(model.requests().is_empty(), "nothing was sent");

    q.ok(&["scope", "allow", "acme", "--binding", "local"]);
    let output = q.run(&["select", sql]);
    assert!(output.status.success(), "{}", stderr(&output));
    let answer = &lines(&output)[0];
    assert_eq!(answer["rows"], json!([["salesforce/prod"]]));
    let tally = &answer["matches"][0];
    assert_eq!((&tally["yes"], &tally["calls"]), (&json!(1), &json!(1)));
    assert_eq!(tally["input_tokens"], 400);
    // What is logged is counts: not the question, and not a row.
    let logged = stderr(&output);
    assert!(logged.contains("\"matches\""), "{logged}");
    assert!(
        !logged.contains("renewing") && !logged.contains("salesforce"),
        "{logged}"
    );

    let output = q.run(&["select", "--text", sql]);
    let text = String::from_utf8(output.stdout).unwrap();
    let statements = tally["statements"].as_u64().unwrap();
    assert!(
        text.contains(&format!(
            "\nMatch 1: asked of {statements} statements: 1 yes, {} no.\n",
            statements - 1
        )),
        "{text}"
    );
    assert_eq!(model.requests().len(), 1, "asked again, it costs nothing");
}

#[test]
fn recall_prints_the_text_that_holds_the_words() {
    let q = Quickstart::ready();
    q.ok(&["ingest", "--input", "events.jsonl"]);
    let answer = &q.ok(&["recall", "Northwind", "renewal", "--scope", "acme"])[0];
    assert_eq!(answer["found"], "matched");
    let bead = &answer["beads"][0];
    assert_eq!(bead["event"]["key"]["source_ns"], "salesforce/prod");
    assert!(
        bead["chunks"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Northwind renewal"),
        "{answer}"
    );
    assert_eq!(q.ok(&["recall", "zeppelin"])[0]["found"], "no_match");

    // As text, the same statement with who said it and when, for a reader.
    let read = |args: &[&str]| {
        let output = q.run(args);
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
        String::from_utf8(output.stdout).unwrap()
    };
    let text = read(&["recall", "--text", "Northwind", "renewal"]);
    assert!(
        text.starts_with("1 match, each word for word.\n\n[1]* 20"),
        "{text}"
    );
    assert!(
        text.ends_with(
            "\n  {\"Amount\":48000,\"Id\":\"006Ak000002XyZa\",\"Name\":\"Northwind renewal\",\
             \"StageName\":\"Closed Won\"}\n"
        ),
        "{text}"
    );
    assert_eq!(
        read(&["recall", "--text", "zeppelin"]),
        "Nothing in memory matches the query.\n"
    );
    // A cap holds for JSON as well, and one too small to be of use is
    // refused.
    let capped = &q.ok(&["recall", "Northwind", "--max-chars", "1000"])[0];
    assert!(capped.to_string().chars().count() <= 1_000, "{capped}");

    // A question in plain language finds the text that holds any of its
    // words, the chunk that holds the most of them first. Asked for all
    // of them, nothing holds them together.
    let question = [
        "recall",
        "is",
        "the",
        "Northwind",
        "renewal",
        "a",
        "zeppelin?",
    ];
    let any = &q.ok(&question)[0];
    assert_eq!(
        (&any["found"], &any["words"]),
        (&json!("matched"), &json!("used"))
    );
    assert!(
        any["beads"][0]["chunks"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Northwind renewal"),
        "{any}"
    );
    let all: Vec<&str> = question.iter().copied().chain(["--match", "all"]).collect();
    assert_eq!(q.ok(&all)[0]["found"], "no_match");

    // A search is the same search, answered with IDs alone, and as deep
    // as it is asked for.
    let recalled = &q.ok(&["recall", "Northwind", "renewal", "--follow", "0"])[0];
    let searched = &q.ok(&["search", "Northwind", "renewal", "--depth", "500"])[0];
    assert_eq!(
        (&searched["found"], &searched["words"]),
        (&json!("matched"), &json!("used"))
    );
    let ids = |beads: &Value, key: &str| -> Vec<String> {
        beads
            .as_array()
            .unwrap()
            .iter()
            .map(|bead| bead[key].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(
        ids(&searched["hits"], "bead_id"),
        ids(&recalled["beads"], "bead_id")
    );
    assert_eq!(
        searched["matched"].as_u64().unwrap() as usize,
        searched["hits"].as_array().unwrap().len()
    );
    // No text and no event comes with a hit.
    let hit = searched["hits"][0].as_object().unwrap();
    let mut keys: Vec<&str> = hit.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["bead_id", "by", "rank"]);
    // Confined to one chunk, it is a search of that chunk alone. A
    // message's chunk has its bead's ID.
    let one = ids(&searched["hits"], "bead_id")[0].clone();
    let confined = &q.ok(&["search", "Northwind", "renewal", "--chunk", &one])[0];
    assert_eq!(ids(&confined["hits"], "bead_id"), [one]);
    assert_eq!(confined["matched"], 1);
    // Kept to the source that sent the record, the search finds it as
    // before. With that source left out, nothing holds the words.
    let kept = &q.ok(&[
        "search",
        "Northwind",
        "renewal",
        "--source",
        "salesforce/prod",
    ])[0];
    assert_eq!(
        (ids(&kept["hits"], "bead_id"), &kept["matched"]),
        (ids(&searched["hits"], "bead_id"), &searched["matched"])
    );
    let left = &q.ok(&[
        "search",
        "Northwind",
        "renewal",
        "--except-source",
        "salesforce/prod",
    ])[0];
    assert_eq!(
        (&left["found"], &left["matched"]),
        (&json!("no_match"), &json!(0))
    );
    let elsewhere = &q.ok(&["recall", "Northwind", "--source", "slack/T01"])[0];
    assert_eq!(elsewhere["found"], "no_match");
    // A name that could not be a source's is refused, and so are the two
    // lists together.
    let refused = q.run(&["search", "Northwind", "--source", ""]);
    assert_eq!(refused.status.code(), Some(1));
    assert!(
        stderr(&refused).contains("must name between 1 and 32 sources"),
        "{}",
        stderr(&refused)
    );
    let both = q.run(&[
        "recall",
        "Northwind",
        "--source",
        "slack/T01",
        "--except-source",
        "docs/drive",
    ]);
    assert!(!both.status.success());
    assert!(
        stderr(&both).contains("cannot be used with"),
        "{}",
        stderr(&both)
    );
    let refused = q.run(&["search", "Northwind", "--depth", "2001"]);
    assert_eq!(refused.status.code(), Some(1));
    assert!(
        stderr(&refused).contains("depth must be"),
        "{}",
        stderr(&refused)
    );

    for (args, problem) in [
        (
            &["recall", "Northwind", "--scope", "elsewhere"][..],
            "not enrolled",
        ),
        (
            &["search", "Northwind", "--scope", "elsewhere"],
            "not enrolled",
        ),
        (&["recall", "Northwind", "--limit", "0"], "limit must be"),
        (&["recall", "Northwind", "--follow", "3"], "follow must be"),
        (
            &["recall", "Northwind", "--max-chars", "999"],
            "max_chars must be",
        ),
    ] {
        let refused = q.run(args);
        assert_eq!(refused.status.code(), Some(1), "{args:?}");
        assert!(
            stderr(&refused).contains(problem),
            "{args:?}: {}",
            stderr(&refused)
        );
    }
}

#[test]
fn bad_lines_are_reported_and_the_rest_admitted() {
    let q = Quickstart::ready();
    let events = std::fs::read_to_string(q.dir.path().join("events.jsonl")).unwrap();
    let mut lines: Vec<&str> = events.lines().collect();
    lines.insert(1, "{not json");
    std::fs::write(q.dir.path().join("events.jsonl"), lines.join("\n")).unwrap();
    let outcomes = q.ok(&["ingest", "--input", "events.jsonl"]);
    assert_eq!(outcomes.len(), 5);
    assert_eq!(outcomes[1]["line"], 2);
    assert_eq!(outcomes[1]["result"]["reason"], "malformed");
    let accepted = outcomes
        .iter()
        .filter(|o| o["result"]["outcome"] == "accepted")
        .count();
    assert_eq!(accepted, 4);
}

#[test]
fn nothing_runs_against_a_database_that_was_not_migrated() {
    let q = Quickstart::new();
    for args in [
        &["ingest", "--input", "events.jsonl"][..],
        &["export"],
        &["scope", "list"],
        &["scope", "add", "acme", "--workspace", "demo"],
    ] {
        let output = q.run(args);
        assert!(!output.status.success(), "{args:?}");
        assert!(
            stderr(&output).contains("core-memory migrate"),
            "{args:?}: {}",
            stderr(&output)
        );
    }
    // `check` validates the config and never connects.
    assert!(!q.ok(&["check"]).is_empty());
}

#[test]
fn events_for_a_scope_that_is_not_enrolled_are_refused() {
    let q = Quickstart::new();
    q.ok(&["migrate"]);
    let outcomes = q.ok(&["ingest", "--input", "events.jsonl"]);
    assert!(
        outcomes
            .iter()
            .all(|o| o["result"]["reason"] == "scope_denied"),
        "{outcomes:?}"
    );
    assert_eq!(q.ok(&["export"]).len(), 0);
}

#[test]
fn a_scope_can_be_paused_resumed_and_revoked() {
    let q = Quickstart::ready();
    assert_eq!(q.ok(&["scope", "pause", "acme"])[0]["was"], "active");
    let paused = q.ok(&["ingest", "--input", "events.jsonl"]);
    assert!(
        paused
            .iter()
            .all(|o| o["result"]["reason"] == "scope_not_active")
    );
    assert_eq!(q.ok(&["scope", "resume", "acme"])[0]["state"], "active");
    let resumed = q.ok(&["ingest", "--input", "events.jsonl"]);
    assert!(resumed.iter().all(|o| o["result"]["outcome"] == "accepted"));

    q.ok(&["scope", "revoke", "acme"]);
    let refused = q.run(&["scope", "resume", "acme"]);
    assert!(!refused.status.success());
    assert!(
        stderr(&refused).contains("enroll it again"),
        "{}",
        stderr(&refused)
    );
    assert_eq!(
        q.ok(&["scope", "add", "acme", "--workspace", "demo"])[0]["result"],
        "reactivated"
    );
    // A scope never moves to another workspace.
    let moved = q.run(&["scope", "add", "acme", "--workspace", "other"]);
    assert!(!moved.status.success());
    assert!(
        stderr(&moved).contains("another workspace"),
        "{}",
        stderr(&moved)
    );
}

#[test]
fn erased_messages_leave_the_export_and_never_come_back() {
    let q = Quickstart::ready();
    q.ok(&["ingest", "--input", "events.jsonl"]);
    let before = q.ok(&["export"]);

    // A reason is required.
    let no_reason = q.run(&[
        "erase",
        "key",
        "--scope",
        "acme",
        "--source-ns",
        "docs/drive",
        "--external-id",
        "cutover-plan.md",
        "--revision",
        "v3",
    ]);
    assert!(!no_reason.status.success());

    let erased = q.ok(&[
        "erase",
        "--reason",
        "user_request",
        "key",
        "--scope",
        "acme",
        "--source-ns",
        "docs/drive",
        "--external-id",
        "cutover-plan.md",
        "--revision",
        "v3",
    ]);
    assert_eq!(erased[0]["result"], "erased");
    let event_id = erased[0]["event_id"].as_str().unwrap().to_string();

    let after = q.ok(&["export"]);
    assert!(after.len() < before.len());
    // The document's event and chunks are gone from the export, with
    // their text. One record says that the event was erased.
    assert!(
        after
            .iter()
            .all(|r| !r.to_string().contains("Billing cutover plan")),
        "no text of the erased document is exported"
    );
    let (erasures, kept): (Vec<_>, Vec<_>) =
        after.iter().partition(|r| r["record_kind"] == "erasure");
    assert!(kept.iter().all(|r| r["event_id"] != event_id.as_str()));
    assert_eq!(erasures.len(), 1);
    assert_eq!(erasures[0]["event_id"], event_id.as_str());
    assert_eq!(erasures[0]["record_key"], format!("erasure:{event_id}"));
    // Erasing again, by ID this time, changes nothing.
    let again = q.ok(&["erase", "--reason", "user_request", "event", &event_id]);
    assert_eq!(again[0]["result"], "already_erased");
    // Without a revision, a key names every revision of the object. None
    // is left here, which is what the command is for: it succeeds, and
    // says that it erased nothing.
    let none_left = q.ok(&[
        "erase",
        "--reason",
        "user_request",
        "key",
        "--scope",
        "acme",
        "--source-ns",
        "docs/drive",
        "--external-id",
        "cutover-plan.md",
    ]);
    assert_eq!(none_left[0]["erased_events"], 0);
    let unknown = q.run(&[
        "erase",
        "--reason",
        "user_request",
        "event",
        "00000000-0000-0000-0000-000000000000",
    ]);
    assert_eq!(unknown.status.code(), Some(3));
    assert_eq!(lines(&unknown)[0]["result"], "unknown");
    // An ID that starts with a hyphen is a value, not an option.
    let hyphen = q.run(&[
        "erase",
        "--reason",
        "user_request",
        "key",
        "--scope",
        "acme",
        "--source-ns",
        "telegram/chat",
        "--external-id",
        "-1001234567890/42",
    ]);
    assert_eq!(hyphen.status.code(), Some(0), "{}", stderr(&hyphen));
    assert_eq!(lines(&hyphen)[0]["external_id"], "-1001234567890/42");

    let outcomes = q.ok(&["ingest", "--input", "events.jsonl"]);
    let tombstoned: Vec<_> = outcomes
        .iter()
        .filter(|o| o["result"]["reason"] == "tombstoned")
        .collect();
    assert_eq!(tombstoned.len(), 1);
    assert_eq!(tombstoned[0]["external_id"], "cutover-plan.md");

    // The CRM record by its key: the one revision it has.
    let record = q.ok(&[
        "erase",
        "--reason",
        "user_request",
        "key",
        "--scope",
        "acme",
        "--source-ns",
        "salesforce/prod",
        "--external-id",
        "006Ak000002XyZaAAB",
    ]);
    assert_eq!(record[0]["erased_events"], 1);

    let rest = q.ok(&[
        "erase",
        "--reason",
        "account_closed",
        "--actor",
        "owner",
        "scope",
        "acme",
    ]);
    assert_eq!(rest[0]["erased_events"], 2);
    // Nothing is left to export but the four erasures.
    let left = q.ok(&["export"]);
    assert_eq!(left.len(), 4);
    assert!(left.iter().all(|r| r["record_kind"] == "erasure"));
    let scopes = q.ok(&["scope", "list"]);
    assert_eq!(
        (&scopes[0]["live_events"], &scopes[0]["erased_events"]),
        (&Value::from(0), &Value::from(4))
    );
}

#[test]
fn a_store_that_cannot_be_reached_is_reported_plainly() {
    let q = Quickstart::new();
    let unreachable = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_core-memory"))
            .args(args)
            .current_dir(q.dir.path())
            // Nothing listens on port 9.
            .env(
                "CORE_MEMORY_DATABASE_URL",
                "postgresql://postgres:x@127.0.0.1:9/postgres?connect_timeout=2",
            )
            .output()
            .unwrap()
    };
    // Every command says the same thing the same way: try again later.
    for args in [
        &["ingest", "--input", "events.jsonl"][..],
        &["export"],
        &["scope", "list"],
        &["erase", "--reason", "x", "scope", "acme"],
        &["migrate"],
    ] {
        let output = unreachable(args);
        assert_eq!(output.status.code(), Some(75), "{args:?}");
        assert!(
            stderr(&output).contains("unavailable"),
            "{args:?}: {}",
            stderr(&output)
        );
        assert!(
            !stderr(&output).contains(":x@"),
            "the password is not printed"
        );
    }

    // No URL at all is a mistake in the setup, not a store to wait for.
    let missing = Command::new(env!("CARGO_BIN_EXE_core-memory"))
        .args(["ingest", "--input", "events.jsonl"])
        .current_dir(q.dir.path())
        .env_remove("CORE_MEMORY_DATABASE_URL")
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(1));
    assert!(
        stderr(&missing).contains("CORE_MEMORY_DATABASE_URL"),
        "{}",
        stderr(&missing)
    );
}

#[test]
fn ingest_stops_at_the_first_event_the_store_cannot_take() {
    let q = Quickstart::ready();
    // A short statement limit, so a held workspace is noticed quickly.
    let config = q.dir.path().join("core-memory.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        format!("[store]\nstatement_timeout_ms = 300\n\n{text}"),
    )
    .unwrap();

    // Another session holds the workspace, as a long erase would.
    let mut holder = q.db.connect();
    holder
        .batch_execute("BEGIN; SELECT core_memory.lock_workspace('demo')")
        .unwrap();
    let stopped = q.run(&["ingest", "--input", "events.jsonl"]);
    assert_eq!(stopped.status.code(), Some(75), "{}", stderr(&stopped));
    let outcomes = lines(&stopped);
    assert_eq!(outcomes.len(), 1, "no later line was tried: {outcomes:?}");
    assert_eq!(outcomes[0]["result"]["outcome"], "busy");
    assert!(
        stderr(&stopped).contains("\"stopped_at_line\":1"),
        "{}",
        stderr(&stopped)
    );
    // A command that governs is told the same.
    let erase = q.run(&["erase", "--reason", "x", "scope", "acme"]);
    assert_eq!(erase.status.code(), Some(75), "{}", stderr(&erase));
    holder.batch_execute("ROLLBACK").unwrap();

    // Running it again stores everything, in the file's order. It has the
    // usual time for that: nothing is held now, and a busy machine takes
    // longer than the short limit over an export.
    std::fs::write(&config, text).unwrap();
    let outcomes = q.ok(&["ingest", "--input", "events.jsonl"]);
    assert!(
        outcomes
            .iter()
            .all(|o| o["result"]["outcome"] == "accepted")
    );
    let seqs: Vec<u64> = q
        .ok(&["export"])
        .iter()
        .filter(|r| r["record_kind"] == "event")
        .map(|r| r["seq"].as_u64().unwrap())
        .collect();
    assert_eq!(seqs, [1, 3, 5, 7]);
}

#[test]
fn a_mistake_in_the_config_is_reported_without_the_database_url() {
    const URL: &str = "postgresql://engine:hunter2@db.internal/memory";
    let q = Quickstart::ready();
    let config = q.dir.path().join("core-memory.toml");
    let original = std::fs::read_to_string(&config).unwrap();
    let hash = core_memory_contract::Sha256Digest::of(b"t");
    // The URL where the syntax breaks, and where other settings belong: a
    // token's id, a listening address, a profile's id, a type's key and a
    // certificate file.
    let mistakes = [
        (format!("[store]\nurl = \"{URL}\"oops\n{original}"), "check"),
        (
            format!(
                "{original}\n[[http.token]]\nid = \"{URL}\"\nsha256 = \"{hash}\"\nscopes = [\"acme\"]\n"
            ),
            "check",
        ),
        (format!("{original}\n[http]\nlisten = \"{URL}\"\n"), "check"),
        (
            original.replace("id = \"acme.crm\"", &format!("id = \"{URL}\"")),
            "check",
        ),
        (
            original.replace("key = \"decision\"", &format!("key = \"{URL}\"")),
            "check",
        ),
        (
            original.replace(
                "\"outcome\", \"action\"",
                &format!("\"outcome\", \"{URL}\""),
            ),
            "check",
        ),
        (format!("[store]\nca_file = \"{URL}\"\n{original}"), "scope"),
    ];
    for (text, command) in mistakes {
        std::fs::write(&config, &text).unwrap();
        let args: &[&str] = if command == "scope" {
            &["scope", "list"]
        } else {
            &["check"]
        };
        let output = q.run(args);
        let said = stderr(&output);
        assert_eq!(output.status.code(), Some(1), "{said}");
        assert!(said.starts_with("core-memory: "), "{said}");
        for part in ["hunter2", "db.internal", "engine:"] {
            assert!(!said.contains(part), "{part}: {said}");
        }
    }
    // The first of them still says where.
    std::fs::write(&config, format!("[store]\nurl = \"{URL}\"oops\n{original}")).unwrap();
    assert!(stderr(&q.run(&["check"])).contains("line 2"));
}

/// `core-memory serve` on a free port, with what it has written to
/// standard error so far.
#[cfg(unix)]
struct Serving {
    child: std::process::Child,
    log: std::io::BufReader<std::process::ChildStderr>,
    addr: std::net::SocketAddr,
}

#[cfg(unix)]
impl Serving {
    fn start(q: &Quickstart, http: &str) -> Self {
        use std::io::BufRead;
        let config = q.dir.path().join("core-memory.toml");
        let text = std::fs::read_to_string(&config).unwrap();
        let hash = core_memory_contract::Sha256Digest::of(b"cm_test_token");
        std::fs::write(
            &config,
            format!(
                "{text}\n[http]\nlisten = \"127.0.0.1:0\"\n{http}\n\n[[http.token]]\nid = \"writer\"\nsha256 = \"{hash}\"\nscopes = [\"acme\"]\n"
            ),
        )
        .unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_core-memory"))
            .arg("serve")
            .current_dir(q.dir.path())
            .env("CORE_MEMORY_DATABASE_URL", &q.db.url)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut log = std::io::BufReader::new(child.stderr.take().unwrap());
        // The server says where it listens once it does. Other lines may
        // come first.
        let mut said = String::new();
        let addr = loop {
            let mut line = String::new();
            if log.read_line(&mut line).unwrap() == 0 {
                let _ = child.wait();
                panic!("serve did not start: {said}");
            }
            said.push_str(&line);
            let listening = serde_json::from_str::<Value>(&line)
                .ok()
                .and_then(|l| l["listening"].as_str().map(str::to_string));
            if let Some(addr) = listening {
                break addr.parse().unwrap();
            }
        };
        Self { child, log, addr }
    }

    /// One request on a connection of its own, and the whole answer.
    fn ask(&self, request: &str) -> String {
        use std::io::{Read, Write};
        let mut stream = std::net::TcpStream::connect(self.addr).unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer
    }

    /// Asks the server to stop, as a service manager does, and returns its
    /// exit status and the rest of what it wrote.
    fn stop(mut self) -> (std::process::ExitStatus, String) {
        use std::io::Read;
        let signalled = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(signalled.success());
        let status = self.child.wait().unwrap();
        let mut rest = String::new();
        self.log.read_to_string(&mut rest).unwrap();
        (status, rest)
    }
}

/// A test that fails before it stops the server must not leave it running.
#[cfg(unix)]
impl Drop for Serving {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(unix)]
#[test]
fn the_server_stops_cleanly_when_it_is_told_to() {
    let q = Quickstart::ready();
    let serving = Serving::start(&q, "shutdown_grace_ms = 300");
    // A request that used a store connection, and a connection that is
    // still open when the server is told to stop and outlives its grace.
    let ready = serving.ask("GET /v1/ready HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    assert!(ready.starts_with("HTTP/1.1 200"), "{ready}");
    let _open = std::net::TcpStream::connect(serving.addr).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(100));

    let (status, log) = serving.stop();
    assert_eq!(status.code(), Some(0), "{log}");
    assert!(!log.contains("panicked"), "{log}");
    assert!(log.contains("finishing requests"), "{log}");
}

#[cfg(unix)]
#[test]
fn the_server_says_why_it_cannot_listen() {
    let q = Quickstart::ready();
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let config = q.dir.path().join("core-memory.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    let hash = core_memory_contract::Sha256Digest::of(b"cm_test_token");
    std::fs::write(
        &config,
        format!(
            "{text}\n[http]\nlisten = \"127.0.0.1:{port}\"\n\n[[http.token]]\nid = \"writer\"\nsha256 = \"{hash}\"\nscopes = [\"acme\"]\n"
        ),
    )
    .unwrap();
    let output = q.run(&["serve"]);
    let said = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{said}");
    assert!(
        said.contains(&format!("cannot listen on 127.0.0.1:{port}")),
        "{said}"
    );
    assert!(!said.contains("panicked"), "{said}");
}

/// The test database's URL with another password.
fn url_with_password(url: &str, password: &str) -> String {
    let (scheme, rest) = url.split_once("://").unwrap();
    let (login, address) = rest.split_once('@').unwrap();
    let user = login.split(':').next().unwrap();
    format!("{scheme}://{user}:{password}@{address}")
}

/// Adds an `[http]` section with one token, listening on `listen`.
fn serve_on(q: &Quickstart, listen: &str, http: &str) {
    let config = q.dir.path().join("core-memory.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    let hash = core_memory_contract::Sha256Digest::of(b"cm_test_token");
    std::fs::write(
        &config,
        format!(
            "{text}\n[http]\nlisten = \"{listen}\"\n{http}\n\n[[http.token]]\nid = \"writer\"\nsha256 = \"{hash}\"\nscopes = [\"acme\"]\n"
        ),
    )
    .unwrap();
}

#[test]
fn a_login_the_store_refuses_is_a_failure_and_not_a_reason_to_wait() {
    let q = Quickstart::ready();
    serve_on(&q, "127.0.0.1:0", "");
    let wrong_password = url_with_password(&q.db.url, "not-the-password");
    let no_such_database = q.db.url_for("cm_t_no_such_database");
    for (url, says) in [
        (&wrong_password, "password authentication failed"),
        (&no_such_database, "does not exist"),
    ] {
        for args in [
            &["migrate"][..],
            &["scope", "list"],
            &["ingest", "--input", "events.jsonl"],
            &["export"],
            &["erase", "--reason", "x", "scope", "acme"],
            &["serve"],
        ] {
            let output = Command::new(env!("CARGO_BIN_EXE_core-memory"))
                .args(args)
                .current_dir(q.dir.path())
                .env("CORE_MEMORY_DATABASE_URL", url)
                .output()
                .unwrap();
            let said = stderr(&output);
            // Running the command again would end the same way.
            assert_eq!(output.status.code(), Some(1), "{args:?}: {said}");
            assert!(
                said.contains("the store refused the connection") && said.contains(says),
                "{args:?}: {said}"
            );
            assert!(!said.contains("not-the-password"), "{said}");
        }
    }
}

#[cfg(unix)]
#[test]
fn a_command_whose_output_no_one_reads_fails_without_a_crash() {
    let q = Quickstart::ready();
    // Something to export.
    q.ok(&["ingest", "--input", "events.jsonl"]);
    for args in [
        &["schema"][..],
        &["schema", "source_event"],
        &["openapi"],
        &["check"],
        &["token"],
        &["scope", "list"],
        &["scope", "pause", "acme"],
        &["export"],
        &["recall", "Northwind"],
        &["select", "SELECT text FROM statements"],
    ] {
        // A pipe whose reading end is already closed.
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let output = Command::new(env!("CARGO_BIN_EXE_core-memory"))
            .args(args)
            .current_dir(q.dir.path())
            .env("CORE_MEMORY_DATABASE_URL", &q.db.url)
            .stdout(writer)
            .output()
            .unwrap();
        let said = stderr(&output);
        assert_eq!(output.status.code(), Some(1), "{args:?}: {said}");
        assert!(
            said.starts_with("core-memory: stdout: "),
            "{args:?}: {said}"
        );
        assert!(!said.contains("panicked"), "{args:?}: {said}");
    }
    // What a command did before it could not say so stays done.
    assert_eq!(q.ok(&["scope", "list"])[0]["state"], "paused");

    // With no one reading the error either, the status still says it.
    let (out_reader, out) = std::io::pipe().unwrap();
    let (err_reader, err) = std::io::pipe().unwrap();
    drop((out_reader, err_reader));
    let status = Command::new(env!("CARGO_BIN_EXE_core-memory"))
        .arg("schema")
        .stdout(out)
        .stderr(err)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(1));
}

#[cfg(unix)]
#[test]
fn the_server_runs_and_stops_cleanly_with_no_one_reading_its_log() {
    use std::io::{Read, Write};
    use std::time::{Duration, Instant};

    /// Ends the server if the test fails before it has.
    struct Running(std::process::Child);
    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let q = Quickstart::ready();
    // A port that was free a moment ago. The server cannot say which one it
    // took, because nothing reads what it says.
    let port = {
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        free.local_addr().unwrap().port()
    };
    serve_on(&q, &format!("127.0.0.1:{port}"), "shutdown_grace_ms = 300");
    let (reader, log) = std::io::pipe().unwrap();
    drop(reader);
    let mut server = Running(
        Command::new(env!("CARGO_BIN_EXE_core-memory"))
            .arg("serve")
            .current_dir(q.dir.path())
            .env("CORE_MEMORY_DATABASE_URL", &q.db.url)
            .stdout(std::process::Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut stream = loop {
        if let Ok(stream) = std::net::TcpStream::connect(("127.0.0.1", port)) {
            break stream;
        }
        let ended = server.0.try_wait().unwrap();
        assert!(ended.is_none(), "the server ended: {ended:?}");
        assert!(Instant::now() < deadline, "the server never listened");
        std::thread::sleep(Duration::from_millis(50));
    };
    // It said where it listens to no one, and went on to serve.
    stream
        .write_all(b"GET /v1/ready HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");

    let signalled = Command::new("kill")
        .args(["-TERM", &server.0.id().to_string()])
        .status()
        .unwrap();
    assert!(signalled.success());
    assert_eq!(server.0.wait().unwrap().code(), Some(0));
}

// ---- reading with a model ----

/// A stand-in for a model server that speaks the chat completions API, on
/// a local port. For every chunk it is shown it answers with the first
/// listed type and marks the chunk's first word as an entity. Of a tool
/// call it says what the tool was and how its output ends. As a judge it
/// goes by a few words in the memories it is shown: see [`judgment`]. It
/// speaks the embeddings API too: see [`embeddings`].
struct StandIn {
    addr: std::net::SocketAddr,
    requests: std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
    /// The status it answers with instead, when not 0.
    failing: std::sync::Arc<std::sync::atomic::AtomicU16>,
}

impl StandIn {
    fn start() -> Self {
        use std::io::{BufRead, Read, Write};
        use std::sync::atomic::Ordering;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let failing = std::sync::Arc::new(std::sync::atomic::AtomicU16::new(0));
        let (seen, status) = (requests.clone(), failing.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        length = value.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; length];
                if reader.read_exact(&mut body).is_err() {
                    continue;
                }
                let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let (line, answer) = match status.load(Ordering::SeqCst) {
                    0 => ("200 OK".to_string(), completion(&request)),
                    code => (
                        format!("{code} Stand-in"),
                        serde_json::json!({"error": {"message": "the stand-in was told to fail"}}),
                    ),
                };
                seen.lock().unwrap().push(request);
                let answer = answer.to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 {line}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
                    answer.len()
                );
            }
        });
        Self {
            addr,
            requests,
            failing,
        }
    }

    fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }

    fn fail_with(&self, status: u16) {
        self.failing
            .store(status, std::sync::atomic::Ordering::SeqCst);
    }

    /// The config lines for a binding that calls this server.
    fn binding(&self) -> String {
        format!(
            "\n[[binding]]\nid = \"local\"\nprovider = \"openai-compatible\"\nendpoint = \"http://{}/v1\"\nmodel = \"stand-in-1\"\nmax_output_tokens = 512\ntimeout_ms = 5000\n",
            self.addr
        )
    }

    /// The config lines for a reader of chunks that calls this server.
    fn config(&self, reader: &str) -> String {
        format!(
            "\n[reader]\nbinding = \"local\"\n{reader}\n{}",
            self.binding()
        )
    }

    /// The config lines for readers of chunks and of tool calls that both
    /// call this server.
    fn config_with_tools(&self) -> String {
        format!(
            "\n[reader]\nbinding = \"local\"\n\n[tool_reader]\nbinding = \"local\"\n{}",
            self.binding()
        )
    }

    /// The config lines for an embedder that calls this server. Its
    /// binding limits no reply: an embedding has none.
    fn config_with_embedder(&self, embedder: &str) -> String {
        format!(
            "\n[embedder]\nbinding = \"embed\"\n{embedder}\n\n[[binding]]\nid = \"embed\"\nprovider = \"openai-compatible\"\nendpoint = \"http://{}/v1\"\nmodel = \"stand-in-embed-1\"\ntimeout_ms = 5000\n",
            self.addr
        )
    }

    /// The config lines for a reader of chunks and a judge that both call
    /// this server. A new bead is judged as soon as its chunk was read.
    fn config_with_judge(&self, judge: &str) -> String {
        format!(
            "\n[reader]\nbinding = \"local\"\n\n[judge]\nbinding = \"local\"\ndebounce_ms = 0\n{judge}\n{}",
            self.binding()
        )
    }
}

/// What the stand-in says as a judge, of the memories `listing` shows. It
/// goes by words in their text, whichever of two memories is the new one:
///
/// - the message that agrees follows from the one that decided;
/// - a message that changes the plan takes the place of the decision,
///   while the decision is current;
/// - two memories about the big bang cutover are parts of one;
/// - the billing migration and the billing cutover are one project under
///   two names.
fn judgment(listing: &Value) -> Value {
    let text = |memory: &Value| memory["text"].as_str().unwrap_or_default().to_string();
    let of = |prefix: char| -> Vec<Value> {
        listing["memories"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|memory| {
                memory["id"]
                    .as_str()
                    .is_some_and(|id| id.starts_with(prefix))
            })
            .cloned()
            .collect()
    };
    let (listed, new) = (of('B'), of('N'));
    let mut names = Vec::new();
    let mut entries = Vec::new();
    for (n, memory) in new.iter().enumerate() {
        let mine = text(memory);
        let mut related = Vec::new();
        for other in listed.iter().chain(&new[..n]) {
            let theirs = text(other);
            let says = |new: &str, other: &str| mine.contains(new) && theirs.contains(other);
            let current = memory["current"] != false && other["current"] != false;
            // An arrow's forward name is said of the new memory, its
            // inverse of the other.
            let arrow = if says("Agreed", "phased cutover") {
                Some("cause-by")
            } else if says("phased cutover", "Agreed") {
                Some("cause")
            } else if says("Change of plan:", "phased cutover") && current {
                Some("repl")
            } else if says("phased cutover", "Change of plan:") && current {
                Some("repl-by")
            } else if says("big bang cutover", "big bang cutover") {
                Some("same-memory")
            } else {
                None
            };
            if let Some(arrow) = arrow {
                related.push(serde_json::json!({"to": other["id"], "arrow": arrow}));
            }
            for (mine, theirs) in [
                ("Billing migration", "Billing cutover"),
                ("Billing cutover", "Billing migration"),
            ] {
                if says(mine, theirs) {
                    names.push(serde_json::json!({
                        "a": memory["id"], "a_name": mine,
                        "b": other["id"], "b_name": theirs,
                    }));
                }
            }
        }
        entries.push(serde_json::json!({"id": memory["id"], "related": related, "unsure": []}));
    }
    serde_json::json!({"new": entries, "names": names})
}

/// What the stand-in says as a judge's check, of the memories `listing`
/// shows beside the new one: the decision no longer stands once the plan
/// has changed, and everything else does.
fn standing(listing: &Value) -> Value {
    let text = |memory: &Value| memory["text"].as_str().unwrap_or_default().to_string();
    let memories: Vec<&Value> = listing["memories"]
        .as_array()
        .into_iter()
        .flatten()
        .collect();
    let is = |memory: &Value, prefix: char| {
        memory["id"]
            .as_str()
            .is_some_and(|id| id.starts_with(prefix))
    };
    let new = memories
        .iter()
        .find(|memory| is(memory, 'N'))
        .map(|memory| text(memory))
        .unwrap_or_default();
    let answers: Vec<Value> = memories
        .iter()
        .filter(|memory| is(memory, 'B'))
        .map(|memory| {
            let replaced = new.contains("Change of plan:")
                && text(memory).contains("phased cutover")
                && memory["current"] != false;
            let now = if replaced { "replaced" } else { "stands" };
            serde_json::json!({"id": memory["id"], "now": now})
        })
        .collect();
    serde_json::json!({"standing": answers})
}

/// A chat completion that reads what the request shows: every chunk of a
/// batch, one tool call, or the memories a judge is to compare.
/// What the stand-in says as an embedder. A text's vector says which of
/// two subjects its words are about, the billing cutover or the Northwind
/// deal, with a last number so that no vector is all zeros.
fn embeddings(inputs: &[Value]) -> Value {
    const SUBJECTS: [&[&str]; 2] = [
        &["billing", "cutover", "ledger", "export", "phase"],
        &["northwind", "renewal", "amount", "closed won"],
    ];
    let data: Vec<Value> = inputs
        .iter()
        .enumerate()
        .map(|(index, text)| {
            let text = text.as_str().unwrap_or_default().to_lowercase();
            let mut vector: Vec<f64> = SUBJECTS
                .iter()
                .map(|words| words.iter().filter(|word| text.contains(**word)).count() as f64)
                .collect();
            vector.push(0.05);
            serde_json::json!({"object": "embedding", "index": index, "embedding": vector})
        })
        .collect();
    serde_json::json!({
        "object": "list",
        "data": data,
        "usage": {"prompt_tokens": 7 * inputs.len(), "total_tokens": 7 * inputs.len()},
    })
}

/// What the stand-in says as a matcher: yes of a statement that speaks of
/// a renewal, and no of every other.
fn matching(listing: &Value) -> Value {
    let answers: Vec<Value> = listing["statements"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| {
            let yes = s["text"].as_str().is_some_and(|t| t.contains("renewal"));
            json!({"id": s["id"], "answer": if yes { "yes" } else { "no" }})
        })
        .collect();
    json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "content": json!({"answers": answers}).to_string(),
                "refusal": null,
            },
            "finish_reason": "stop",
        }],
        "usage": {"prompt_tokens": 400, "completion_tokens": 30},
    })
}

fn completion(request: &Value) -> Value {
    if let Some(inputs) = request["input"].as_array() {
        return embeddings(inputs);
    }
    let user = request["messages"][1]["content"]
        .as_str()
        .unwrap_or_default();
    // A judge is shown one JSON document of several lines, and after it,
    // when its last reply was turned down, what was wrong with that reply.
    let listing: Value = serde_json::from_str(
        user.split("\n\nYour previous reply")
            .next()
            .unwrap_or_default(),
    )
    .unwrap_or(Value::Null);
    if listing["question"].is_string() {
        return matching(&listing);
    }
    if listing["new"].is_array() {
        // A check is asked whether each memory still stands, in
        // instructions of its own, and answers in a shape of its own.
        let check = request["messages"][0]["content"]
            .as_str()
            .is_some_and(|system| system.starts_with("You check whether memories still stand."));
        let said = if check {
            standing(&listing)
        } else {
            judgment(&listing)
        };
        return serde_json::json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": said.to_string(),
                    "refusal": null,
                },
                "finish_reason": "stop",
            }],
            // As a judge the stand-in says it read none of the prompt from
            // a cache. As a reader it says nothing of one.
            "usage": {"prompt_tokens": 900, "completion_tokens": 70,
                      "prompt_tokens_details": {"cached_tokens": 0}},
        });
    }
    let shown: Value =
        serde_json::from_str(user.lines().next().unwrap_or_default()).unwrap_or(Value::Null);
    if let Some(tool) = shown["tool"].as_str() {
        let last_line = shown["output"]
            .as_str()
            .and_then(|output| output.lines().last())
            .unwrap_or_default();
        let reading = serde_json::json!({
            "action": format!("Called {tool}"),
            "outcome": format!("Its output ends: {last_line}"),
            "status": if shown["tool_reported_error"] == true { "failed" } else { "succeeded" },
        });
        return serde_json::json!({
            "choices": [{
                "message": {"role": "assistant", "content": reading.to_string(), "refusal": null},
                "finish_reason": "stop",
            }],
            "usage": {"prompt_tokens": 700, "completion_tokens": 40},
        });
    }
    // The types follow the instructions, as their last line.
    let system = request["messages"][0]["content"]
        .as_str()
        .unwrap_or_default();
    let listed: Value = system
        .rsplit_once('\n')
        .and_then(|(_, types)| serde_json::from_str(types).ok())
        .unwrap_or(Value::Null);
    let first_type = listed["types"][0]["key"].clone();
    let items: Vec<Value> = shown["chunks"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|chunk| {
            let first_word = chunk["text"]
                .as_str()
                .and_then(|text| text.split_whitespace().next())
                .unwrap_or_default();
            serde_json::json!({
                "chunk": chunk["chunk"],
                "type": first_type,
                "entities": [{"text": first_word, "kind": "other"}],
                "actions": [],
                "outcomes": [],
            })
        })
        .collect();
    serde_json::json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "content": serde_json::json!({"items": items}).to_string(),
                "refusal": null,
            },
            "finish_reason": "stop",
        }],
        "usage": {"prompt_tokens": 400, "completion_tokens": 60},
    })
}

impl Quickstart {
    /// Adds lines to the config file.
    fn configure(&self, more: &str) {
        let config = self.dir.path().join("core-memory.toml");
        let text = std::fs::read_to_string(&config).unwrap();
        std::fs::write(&config, format!("{text}{more}")).unwrap();
    }
}

fn of_kind<'a>(records: &'a [Value], kind: &str) -> Vec<&'a Value> {
    records
        .iter()
        .filter(|r| r["record_kind"] == kind)
        .collect()
}

#[test]
fn chunks_are_read_once_their_scope_allows_the_model() {
    let model = StandIn::start();
    let destination = model.addr.to_string();
    let q = Quickstart::ready();
    q.configure(&model.config("batch_size = 3"));

    // The config names the binding, and where it would send text.
    let checked = q.ok(&["check"]);
    assert!(
        checked
            .iter()
            .any(|l| l["binding"] == "local" && l["destination"] == destination.as_str()),
        "{checked:?}"
    );
    assert!(checked.iter().any(|l| l["reader"]["binding"] == "local"));

    // Admission queues every chunk, and nothing is sent yet.
    q.ok(&["ingest", "--input", "events.jsonl"]);
    let stored = q.ok(&["export"]);
    let chunks = of_kind(&stored, "chunk");
    assert_eq!(q.ok(&["read", "status"])[0]["ready"], chunks.len());
    assert!(of_kind(&stored, "chunk_read").is_empty());

    // Without the scope's consent no text leaves.
    let put_off = q.ok(&["read", "run"]);
    assert!(!put_off.is_empty());
    assert!(
        put_off
            .iter()
            .all(|b| b["read"]["problem"] == "no_consent" && b["read"]["calls"] == 0),
        "{put_off:?}"
    );
    assert!(model.requests().is_empty());

    // Consent is to the binding's destination, and takes effect at once.
    let allowed = q.ok(&["scope", "allow", "acme", "--binding", "local"]);
    assert_eq!(
        (&allowed[0]["destination"], &allowed[0]["changed"]),
        (&Value::from(destination.as_str()), &Value::from(true))
    );
    assert_eq!(
        q.ok(&["scope", "list"])[0]["allowed"],
        serde_json::json!([destination])
    );
    let batches = q.ok(&["read", "run"]);
    let read: u64 = batches
        .iter()
        .map(|b| b["read"]["stored"].as_u64().unwrap())
        .sum();
    assert_eq!(read, chunks.len() as u64, "{batches:?}");
    assert!(batches.iter().all(|b| b["read"]["problem"].is_null()));
    // One call for each batch of at most three chunks of one profile.
    let requests = model.requests();
    assert_eq!(requests.len(), batches.len());
    assert!(requests.iter().all(|r| r["model"] == "stand-in-1"));

    // What was read is exported after the chunks: a type from the
    // vocabulary and ranges of the chunk's own text. No text of the model's.
    let records = q.ok(&["export"]);
    let reads = of_kind(&records, "chunk_read");
    assert_eq!(reads.len(), chunks.len());
    for read in &reads {
        let chunk = chunks
            .iter()
            .find(|c| c["chunk_id"] == read["chunk_id"])
            .unwrap();
        let text = chunk["text"].as_str().unwrap();
        let span = &read["spans"][0];
        let (start, end) = (
            span["byte_start"].as_u64().unwrap() as usize,
            span["byte_end"].as_u64().unwrap() as usize,
        );
        assert_eq!(
            Some(&text[start..end]),
            text.split_whitespace().next(),
            "{read}"
        );
        assert_eq!(span["kind"], "entity");
        assert!(read["type"]["key"].is_string(), "{read}");
        assert_eq!(read["reader"]["binding_id"], "local");
        assert!(read.get("text").is_none() && span.get("text").is_none());
    }
    assert_eq!(q.ok(&["read", "status"])[0]["ready"], 0);
    // Nothing is due, so nothing is sent again.
    assert!(q.ok(&["read", "run"]).is_empty());
    assert_eq!(model.requests().len(), requests.len());

    // Erasing a message removes what was read in it.
    let erased = reads[0]["chunk_id"].clone();
    let event_id = chunks.iter().find(|c| c["chunk_id"] == erased).unwrap()["event_id"]
        .as_str()
        .unwrap()
        .to_string();
    q.ok(&["erase", "--reason", "user_request", "event", &event_id]);
    let after = q.ok(&["export"]);
    assert!(
        of_kind(&after, "chunk_read")
            .iter()
            .all(|r| r["chunk_id"] != erased)
    );
    assert_eq!(of_kind(&after, "erasure").len(), 1);

    // Consent withdrawn, the next chunk is not sent.
    let withdrawn = q.ok(&["scope", "disallow", "acme", "--destination", &destination]);
    assert_eq!(withdrawn[0]["changed"], true);
    std::fs::write(
        q.dir.path().join("more.jsonl"),
        r#"{"scope":"acme","source_ns":"slack/T01","external_id":"later","profile_id":"core.chat_transcript","media_type":"text/plain","content":{"text":"Written after consent was withdrawn."},"parser_contract_version":"1"}"#,
    )
    .unwrap();
    q.ok(&["ingest", "--input", "more.jsonl"]);
    let refused = q.ok(&["read", "run"]);
    assert_eq!(refused[0]["read"]["problem"], "no_consent");
    assert_eq!(model.requests().len(), requests.len());
}

#[test]
fn several_workers_read_every_chunk_once() {
    let model = StandIn::start();
    let q = Quickstart::ready();
    q.configure(&model.config("batch_size = 1\nworkers = 4"));
    q.ok(&["scope", "allow", "acme", "--binding", "local"]);
    let many: Vec<String> = (1..=12)
        .map(|n| {
            format!(
                r#"{{"scope":"acme","source_ns":"slack/T01","external_id":"m{n}","profile_id":"core.chat_transcript","media_type":"text/plain","content":{{"text":"Message {n} of twelve."}},"parser_contract_version":"1"}}"#
            )
        })
        .collect();
    std::fs::write(q.dir.path().join("many.jsonl"), many.join("\n")).unwrap();
    q.ok(&["ingest", "--input", "many.jsonl"]);
    let chunks = of_kind(&q.ok(&["export"]), "chunk").len();
    assert_eq!(chunks, 12);

    let rounds = q.ok(&["read", "run"]);
    assert_eq!(rounds.len(), chunks, "{rounds:?}");
    assert!(
        rounds.iter().all(|r| r["read"]["stored"] == 1),
        "{rounds:?}"
    );
    // No chunk was sent twice: each was handed to one worker.
    let sent: Vec<String> = model
        .requests()
        .iter()
        .map(|r| {
            let user = r["messages"][1]["content"].as_str().unwrap();
            let shown: Value = serde_json::from_str(user).unwrap();
            shown["chunks"][0]["text"].as_str().unwrap().to_string()
        })
        .collect();
    let distinct: std::collections::BTreeSet<&String> = sent.iter().collect();
    assert_eq!((sent.len(), distinct.len()), (chunks, chunks));
    assert_eq!(of_kind(&q.ok(&["export"]), "chunk_read").len(), chunks);
    assert_eq!(q.ok(&["read", "status"])[0]["ready"], 0);

    // More workers than the reader may have is a mistake in the config.
    let config = q.dir.path().join("core-memory.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, text.replace("workers = 4", "workers = 17")).unwrap();
    let refused = q.run(&["read", "run"]);
    assert_eq!(refused.status.code(), Some(1), "{}", stderr(&refused));
    assert!(
        stderr(&refused).contains("reader.workers must be 1 to 16"),
        "{}",
        stderr(&refused)
    );
}

#[test]
fn what_was_stored_before_a_reader_is_queued_and_failed_reads_are_retried() {
    let model = StandIn::start();
    let q = Quickstart::ready();
    // No reader yet: nothing is queued, and reading is refused by name.
    q.ok(&["ingest", "--input", "events.jsonl"]);
    let none = q.run(&["read", "run"]);
    assert_eq!(none.status.code(), Some(1));
    assert!(stderr(&none).contains("[reader]"), "{}", stderr(&none));

    q.configure(&model.config("max_attempts = 1"));
    q.ok(&["scope", "allow", "acme", "--binding", "local"]);
    assert_eq!(q.ok(&["read", "status"])[0]["ready"], 0);
    assert!(q.ok(&["read", "run"]).is_empty());
    let chunks = of_kind(&q.ok(&["export"]), "chunk").len();
    assert_eq!(q.ok(&["read", "queue", "acme"])[0]["queued"], chunks);
    assert_eq!(q.ok(&["read", "queue", "acme"])[0]["queued"], 0);

    // The provider turns the binding down. Each run tries it once, and
    // with one attempt allowed, the reads are set aside for an operator.
    model.fail_with(401);
    let mut failed = Vec::new();
    loop {
        let rounds = q.ok(&["read", "run"]);
        assert!(rounds.len() <= 1, "{rounds:?}");
        if rounds.is_empty() {
            break;
        }
        failed.extend(rounds);
    }
    assert!(
        failed
            .iter()
            .all(|b| b["read"]["problem"] == "binding_rejected" && b["read"]["stored"] == 0),
        "{failed:?}"
    );
    let status = &q.ok(&["read", "status"])[0];
    assert_eq!(
        (&status["failed"], &status["problems"]["binding_rejected"]),
        (&Value::from(chunks), &Value::from(chunks))
    );
    assert!(q.ok(&["read", "run"]).is_empty());

    // Fixed, and told to try again.
    model.fail_with(0);
    assert_eq!(q.ok(&["read", "retry"])[0]["retried"], chunks);
    let batches = q.ok(&["read", "run"]);
    let read: u64 = batches
        .iter()
        .map(|b| b["read"]["stored"].as_u64().unwrap())
        .sum();
    assert_eq!(read, chunks as u64);
    assert_eq!(of_kind(&q.ok(&["export"]), "chunk_read").len(), chunks);

    // Read with one reader, the chunks are queued again only on request,
    // and only when the reader differs.
    assert_eq!(q.ok(&["read", "queue", "acme", "--reread"])[0]["queued"], 0);
    let config = q.dir.path().join("core-memory.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, text.replace("stand-in-1", "stand-in-2")).unwrap();
    assert_eq!(q.ok(&["read", "queue", "acme"])[0]["queued"], 0);
    assert_eq!(
        q.ok(&["read", "queue", "acme", "--reread"])[0]["queued"],
        chunks
    );

    // A scope that is not enrolled, and one that is paused.
    let unknown = q.run(&["read", "queue", "nowhere"]);
    assert_eq!(unknown.status.code(), Some(1));
    assert!(stderr(&unknown).contains("not enrolled"));
    q.ok(&["scope", "pause", "acme"]);
    let paused = q.run(&["read", "queue", "acme"]);
    assert_eq!(paused.status.code(), Some(1));
    assert!(stderr(&paused).contains("paused"), "{}", stderr(&paused));
}

#[test]
fn a_binding_the_provider_turns_down_is_tried_once_per_run() {
    for workers in [1u64, 3] {
        let model = StandIn::start();
        let q = Quickstart::ready();
        q.configure(&model.config(&format!("batch_size = 1\nworkers = {workers}")));
        q.ok(&["scope", "allow", "acme", "--binding", "local"]);
        q.ok(&["ingest", "--input", "events.jsonl"]);
        let chunks = of_kind(&q.ok(&["export"]), "chunk").len() as u64;
        assert!(chunks > workers, "the test needs more batches than workers");

        // A wrong key fails every call alike: one is made, and the rest of
        // the queue waits instead of spending the day's budget on more.
        // Workers that had already sent a call when the first was turned
        // down make one each, and no more.
        model.fail_with(401);
        let rounds = q.ok(&["read", "run"]);
        let made = rounds.len() as u64;
        assert!((1..=workers).contains(&made), "{rounds:?}");
        assert!(
            rounds
                .iter()
                .all(|round| round["read"]["problem"] == "binding_rejected"),
            "{rounds:?}"
        );
        assert_eq!(model.requests().len() as u64, made);
        let status = &q.ok(&["read", "status"])[0];
        assert_eq!(
            (&status["ready"], &status["failed"]),
            (&Value::from(chunks), &Value::from(0))
        );

        // Fixed: what was not tried is read at once, and the chunks whose
        // calls were turned down wait out their pause.
        model.fail_with(0);
        let read: u64 = q
            .ok(&["read", "run"])
            .iter()
            .map(|round| round["read"]["stored"].as_u64().unwrap())
            .sum();
        assert_eq!(read, chunks - made);
    }
}

#[cfg(unix)]
#[test]
fn the_service_reads_what_it_admits_and_still_stops_cleanly() {
    use std::io::{Read, Write};

    let model = StandIn::start();
    let q = Quickstart::ready();
    q.configure(&model.config(""));
    q.ok(&["scope", "allow", "acme", "--binding", "local"]);
    let serving = Serving::start(&q, "shutdown_grace_ms = 2000");

    let body = r#"{"scope":"acme","source_ns":"slack/T01","external_id":"served","profile_id":"core.chat_transcript","media_type":"text/plain","content":{"text":"Priya shipped the export on Friday."},"parser_contract_version":"1"}"#;
    let mut stream = std::net::TcpStream::connect(serving.addr).unwrap();
    write!(
        stream,
        "POST /v1/events HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer cm_test_token\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");

    // The reader beside the server picks the chunk up within a few seconds.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let reads = loop {
        let reads = of_kind(&q.ok(&["export"]), "chunk_read").len();
        if reads > 0 || std::time::Instant::now() > deadline {
            break reads;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    };
    assert_eq!(reads, 1);
    assert_eq!(model.requests().len(), 1);

    let (status, log) = serving.stop();
    assert_eq!(status.code(), Some(0), "{log}");
    assert!(!log.contains("panicked"), "{log}");
    // The log says a chunk was read, and nothing of what it said.
    assert!(log.contains("\"stored\":1"), "{log}");
    assert!(!log.contains("Priya"), "{log}");
}

#[test]
fn tool_calls_are_read_whole_and_what_was_read_is_exported() {
    let model = StandIn::start();
    let q = Quickstart::ready();
    q.configure(&model.config_with_tools());
    let checked = q.ok(&["check"]);
    assert!(
        checked
            .iter()
            .any(|l| l["tool_reader"]["binding"] == "local"),
        "{checked:?}"
    );

    // One message and one call of a tool with a long, repetitive output.
    let output: Vec<String> = (1..=300)
        .map(|i| format!("test case_{i} ... ok"))
        .chain(["test result: FAILED. 300 passed; 2 failed".to_string()])
        .collect();
    let message = serde_json::json!({
        "scope": "acme", "source_ns": "agent/s1", "external_id": "msg_1",
        "profile_id": "core.chat_transcript", "media_type": "text/plain",
        "actor": {"id": "agent-1", "kind": "agent", "role": "assistant"},
        "content": {"text": "Running the tests before I change the exporter."},
        "parser_contract_version": "agent-log/1"
    });
    let call = serde_json::json!({
        "scope": "acme", "source_ns": "agent/s1", "external_id": "toolu_01",
        "profile_id": "core.tool_call", "media_type": "application/json",
        "content": {"tool_call": {
            "tool": "Bash",
            "input": {"command": "cargo test -p exporter"},
            "output": output.join("\n"),
            "is_error": true
        }},
        "structure": {"parent": {"external_id": "msg_1"}},
        "parser_contract_version": "agent-log/1"
    });
    std::fs::write(
        q.dir.path().join("session.jsonl"),
        format!("{message}\n{call}\n"),
    )
    .unwrap();
    let admitted = q.ok(&["ingest", "--input", "session.jsonl"]);
    assert!(
        admitted
            .iter()
            .all(|line| line["result"]["outcome"] == "accepted"),
        "{admitted:?}"
    );
    let call_id = admitted[1]["result"]["event_id"]
        .as_str()
        .unwrap()
        .to_string();

    // One line for each kind of work: the message's chunk, and the call.
    let status = q.ok(&["read", "status"]);
    assert_eq!(
        (&status[0]["work"], &status[0]["ready"]),
        (&Value::from("chunk_read"), &Value::from(1))
    );
    assert_eq!(
        (&status[1]["work"], &status[1]["ready"]),
        (&Value::from("tool_read"), &Value::from(1))
    );

    // Nothing is sent until the scope allows the model.
    let put_off = q.ok(&["read", "run"]);
    assert_eq!(put_off.len(), 2, "{put_off:?}");
    assert!(put_off.iter().all(|r| r["read"]["problem"] == "no_consent"));
    assert!(model.requests().is_empty());
    q.ok(&["scope", "allow", "acme", "--binding", "local"]);

    // Both kinds are read by one run: the chunk in a batch, the call alone.
    let rounds = q.ok(&["read", "run"]);
    assert_eq!(rounds.len(), 2, "{rounds:?}");
    assert!(rounds.iter().all(|r| r["read"]["problem"].is_null()));
    let read: Vec<(u64, u64)> = rounds
        .iter()
        .map(|r| {
            (
                r["read"]["chunks"].as_u64().unwrap(),
                r["read"]["tool_calls"].as_u64().unwrap(),
            )
        })
        .collect();
    assert!(read.contains(&(1, 0)) && read.contains(&(0, 1)), "{read:?}");

    // The model was shown the call with the repetition taken out, and
    // none of the 300 passing lines but the first.
    let shown: Vec<Value> = model
        .requests()
        .iter()
        .filter_map(|request| {
            serde_json::from_str::<Value>(request["messages"][1]["content"].as_str()?).ok()
        })
        .filter(|shown| shown["tool"] == "Bash")
        .collect();
    assert_eq!(shown.len(), 1);
    let output_shown = shown[0]["output"].as_str().unwrap();
    assert!(
        output_shown.contains("[... 299 more lines like the one above]"),
        "{output_shown}"
    );
    assert!(!output_shown.contains("case_17"), "{output_shown}");

    // What was read is exported after the event it is about.
    let records = q.ok(&["export"]);
    let outcomes = of_kind(&records, "tool_outcome");
    assert_eq!(outcomes.len(), 1);
    let outcome = outcomes[0];
    assert_eq!(outcome["event_id"], call_id.as_str());
    assert_eq!(outcome["bead_id"], call_id.as_str());
    assert_eq!(outcome["status"], "failed");
    assert_eq!(outcome["action"], "Called Bash");
    assert_eq!(
        outcome["outcome"],
        "Its output ends: test result: FAILED. 300 passed; 2 failed"
    );
    assert_eq!(outcome["compressor"]["id"], "tool.lines");
    assert_eq!(outcome["reader"]["binding_id"], "local");
    assert_eq!(of_kind(&records, "chunk_read").len(), 1);
    let event = records
        .iter()
        .find(|r| r["record_kind"] == "event" && r["event_id"] == call_id.as_str())
        .unwrap();
    assert_eq!(event["content_kind"], "tool_call");
    assert_eq!(event["tool_call"]["tool"], "Bash");
    assert!(event["seq"].as_u64() < outcome["seq"].as_u64());
    let status = q.ok(&["read", "status"]);
    assert!(status.iter().all(|line| line["ready"] == 0), "{status:?}");

    // Erasing the call takes what was read in it out of the export.
    q.ok(&["erase", "--reason", "user_request", "event", &call_id]);
    let after = q.ok(&["export"]);
    assert!(of_kind(&after, "tool_outcome").is_empty());
    assert_eq!(of_kind(&after, "chunk_read").len(), 1);
    // Nothing is left to queue: the message was read, the call is gone.
    let queued = q.ok(&["read", "queue", "acme"]);
    assert_eq!(
        queued
            .iter()
            .map(|line| (
                line["work"].as_str().unwrap(),
                line["queued"].as_u64().unwrap()
            ))
            .collect::<Vec<_>>(),
        [("chunk_read", 0), ("tool_read", 0)]
    );
}

// ---- judging ----

/// The judged lines among what `read run` printed.
fn judged(rounds: &[Value]) -> Vec<&Value> {
    rounds
        .iter()
        .filter_map(|line| line.get("judged"))
        .collect()
}

/// The sum of one count over the judge's rounds.
fn sum(rounds: &[&Value], count: &str) -> u64 {
    rounds
        .iter()
        .map(|round| round[count].as_u64().unwrap())
        .sum()
}

/// The queue's line for one kind of work.
fn queue_of<'a>(lines: &'a [Value], work: &str) -> &'a Value {
    lines
        .iter()
        .find(|line| line["work"] == work)
        .unwrap_or_else(|| panic!("no line for {work}: {lines:?}"))
}

/// The totals among what `read run` logged.
fn totals(ran: &Output) -> Value {
    stderr(ran)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|line| line.get("queued").is_some())
        .map(|line| line["read"].clone())
        .unwrap_or_else(|| panic!("no totals: {}", stderr(ran)))
}

#[test]
fn a_cache_count_is_printed_only_where_the_provider_gave_one() {
    // The stand-in says nothing of a cache when it reads chunks, and that
    // it read none of the prompt from one when it judges. Like every
    // server of its API, it never says what it wrote to one.
    let model = StandIn::start();
    let q = Quickstart::ready();
    q.configure(&model.config_with_judge(""));
    q.ok(&["ingest", "--input", "events.jsonl"]);

    // Without consent no call is made, so no provider said anything: the
    // counts are not known, beside token counts of zero.
    let put_off = q.run(&["read", "run"]);
    assert!(put_off.status.success(), "{}", stderr(&put_off));
    let rounds = lines(&put_off);
    assert!(!rounds.is_empty() && model.requests().is_empty());
    for round in &rounds {
        let read = &round["read"];
        assert_eq!(
            (&read["calls"], &read["input_tokens"]),
            (&json!(0), &json!(0)),
            "{round}"
        );
        assert_eq!(read.get("cache_read_tokens"), Some(&Value::Null), "{round}");
        assert_eq!(
            read.get("cache_write_tokens"),
            Some(&Value::Null),
            "{round}"
        );
    }
    let nothing = totals(&put_off);
    assert_eq!(
        nothing.get("cache_read_tokens"),
        Some(&Value::Null),
        "{nothing}"
    );

    q.ok(&["scope", "allow", "acme", "--binding", "local"]);
    q.db.connect()
        .batch_execute("UPDATE core_memory.work SET not_before = now() - interval '1 second'")
        .unwrap();
    let ran = q.run(&["read", "run"]);
    assert!(ran.status.success(), "{}", stderr(&ran));
    let rounds = lines(&ran);
    let reads: Vec<&Value> = rounds.iter().filter_map(|line| line.get("read")).collect();
    let judgments = judged(&rounds);
    assert!(!reads.is_empty() && !judgments.is_empty(), "{rounds:?}");
    // A reply that left the count out did not say zero: the round's tokens
    // are counted and what it read from a cache is not known.
    for read in &reads {
        assert!(
            read["input_tokens"].as_u64().is_some_and(|n| n > 0),
            "{read}"
        );
        assert_eq!(read.get("cache_read_tokens"), Some(&Value::Null), "{read}");
        assert_eq!(read.get("cache_write_tokens"), Some(&Value::Null), "{read}");
    }
    // A reply that said none is a count of zero.
    for judgment in &judgments {
        assert_eq!(judgment["cache_read_tokens"], json!(0), "{judgment}");
        assert_eq!(
            judgment.get("cache_write_tokens"),
            Some(&Value::Null),
            "{judgment}"
        );
    }
    // The run's tokens are those of every reply, so a sum of what the
    // judge's replies read would not be the run's.
    let mixed = totals(&ran);
    assert!(
        mixed["input_tokens"].as_u64().is_some_and(|n| n > 0),
        "{mixed}"
    );
    assert_eq!(
        mixed.get("cache_read_tokens"),
        Some(&Value::Null),
        "{mixed}"
    );
    assert_eq!(
        mixed.get("cache_write_tokens"),
        Some(&Value::Null),
        "{mixed}"
    );

    // A run in which every reply gave the count: a judge alone.
    let q = Quickstart::ready();
    q.configure(&format!(
        "\n[judge]\nbinding = \"local\"\ndebounce_ms = 0\n{}",
        model.binding()
    ));
    q.ok(&["ingest", "--input", "events.jsonl"]);
    q.ok(&["scope", "allow", "acme", "--binding", "local"]);
    let ran = q.run(&["read", "run"]);
    assert!(ran.status.success(), "{}", stderr(&ran));
    let rounds = lines(&ran);
    let judgments = judged(&rounds);
    assert!(
        !judgments.is_empty() && judgments.len() == rounds.len(),
        "{rounds:?}"
    );
    assert!(
        judgments
            .iter()
            .all(|judgment| judgment["cache_read_tokens"] == json!(0)),
        "{rounds:?}"
    );
    let all = totals(&ran);
    assert!(all["calls"].as_u64().is_some_and(|n| n > 0), "{all}");
    assert_eq!(all["cache_read_tokens"], json!(0), "{all}");
    assert_eq!(all.get("cache_write_tokens"), Some(&Value::Null), "{all}");
}

#[test]
fn new_beads_are_judged_and_what_the_judge_said_is_exported() {
    let model = StandIn::start();
    let destination = model.addr.to_string();
    let q = Quickstart::ready();
    q.configure(&model.config_with_judge(""));

    // The config names the judge, where it would send text, and whether an
    // arrow that changes what is current is read twice.
    let checked = q.ok(&["check"]);
    let judge = checked
        .iter()
        .find_map(|line| line.get("judge"))
        .unwrap_or_else(|| panic!("{checked:?}"));
    assert_eq!(
        (
            &judge["binding"],
            &judge["destination"],
            &judge["second_read"]
        ),
        (
            &Value::from("local"),
            &Value::from(destination.as_str()),
            &Value::from(true)
        )
    );

    // Admission queues every bead for the judge. There are six kinds of
    // work, and a line for each.
    q.ok(&["ingest", "--input", "events.jsonl"]);
    let status = q.ok(&["read", "status"]);
    assert_eq!(
        status.iter().map(|line| &line["work"]).collect::<Vec<_>>(),
        [
            "chunk_read",
            "tool_read",
            "judge",
            "second_read",
            "pair_read",
            "embed"
        ]
    );
    assert_eq!(queue_of(&status, "judge")["ready"], 4);

    // Without the scope's consent its chunks are not read, and a bead
    // waits for its chunk to be read: the judge is shown its type. So
    // nothing is shown to the judge either.
    let put_off = q.ok(&["read", "run"]);
    assert!(
        !put_off.is_empty() && judged(&put_off).is_empty(),
        "{put_off:?}"
    );
    assert!(
        put_off
            .iter()
            .all(|round| round["read"]["problem"] == "no_consent"),
        "{put_off:?}"
    );
    assert!(model.requests().is_empty());
    assert!(of_kind(&q.ok(&["export"]), "verdict").is_empty());

    // With it, the chunks are read and then their beads are judged: every
    // pair once, whichever of the two the judge was handed first.
    q.ok(&["scope", "allow", "acme", "--binding", "local"]);
    // Work that was put off is due again after a while. It is told to be
    // due now.
    q.db.connect()
        .batch_execute("UPDATE core_memory.work SET not_before = now() - interval '1 second'")
        .unwrap();
    let rounds = q.ok(&["read", "run"]);
    let read = judged(&rounds);
    assert!(
        read.iter().all(|round| round["problem"].is_null()),
        "{rounds:?}"
    );
    assert_eq!(
        (
            sum(&read, "judged"),
            sum(&read, "verdicts"),
            sum(&read, "edges"),
            sum(&read, "names")
        ),
        (4, 6, 1, 1),
        "{rounds:?}"
    );
    assert!(read.iter().all(|round| round["workspace"] == "demo"));
    let status = q.ok(&["read", "status"]);
    assert_eq!(queue_of(&status, "judge")["ready"], 0);

    // What the judge said is exported after what it is about: a verdict
    // for every pair, the one relationship it saw, and the two places
    // where one name stands. Nothing of it is text.
    let records = q.ok(&["export"]);
    let chunks = of_kind(&records, "chunk");
    let verdicts = of_kind(&records, "verdict");
    assert_eq!(verdicts.len(), 6);
    let text_of = |bead: &Value| {
        chunks
            .iter()
            .find(|chunk| chunk["chunk_id"] == *bead)
            .map(|chunk| chunk["text"].as_str().unwrap().to_string())
            .unwrap_or_else(|| panic!("no chunk {bead}"))
    };
    for verdict in &verdicts {
        assert_eq!(verdict["judge"]["binding_id"], "local");
        assert!(verdict.get("scope").is_none() && verdict.get("text").is_none());
    }
    let related: Vec<_> = verdicts
        .iter()
        .filter(|verdict| verdict["verdict"] != "none")
        .collect();
    assert_eq!(related.len(), 1, "{verdicts:?}");
    assert_eq!(
        (
            &related[0]["verdict"],
            &related[0]["arrow"],
            &related[0]["direction"]
        ),
        (
            &Value::from("leadsto"),
            &Value::from("cause"),
            &Value::from("earlier_to_later")
        )
    );
    let edges = of_kind(&records, "edge");
    assert_eq!(edges.len(), 1);
    assert_eq!(
        (&edges[0]["edge_type"], &edges[0]["arrow"]),
        (&Value::from("leadsto"), &Value::from("cause"))
    );
    assert!(text_of(&edges[0]["from_bead"]).contains("phased cutover"));
    assert!(text_of(&edges[0]["to_bead"]).starts_with("Agreed"));
    let links = of_kind(&records, "name_link");
    assert_eq!(links.len(), 1);
    let mut linked: Vec<String> = [
        ("a_bead", "a_start", "a_end"),
        ("b_bead", "b_start", "b_end"),
    ]
    .iter()
    .map(|(bead, start, end)| {
        let text = text_of(&links[0][*bead]);
        let (start, end) = (
            links[0][*start].as_u64().unwrap() as usize,
            links[0][*end].as_u64().unwrap() as usize,
        );
        text[start..end].to_string()
    })
    .collect();
    linked.sort();
    assert_eq!(linked, ["Billing cutover", "Billing migration"]);
    for line in records.iter().filter(|r| {
        matches!(
            r["record_kind"].as_str(),
            Some("verdict" | "edge" | "name_link")
        )
    }) {
        let line = line.to_string();
        assert!(
            !line.contains("cutover") && !line.contains("Billing"),
            "{line}"
        );
    }
    // Nothing is due, so nothing is sent again.
    let sent = model.requests().len();
    assert!(q.ok(&["read", "run"]).is_empty());
    assert_eq!(model.requests().len(), sent);

    // A message that changes the plan, and one more about the new plan.
    // The judge says the first takes the decision's place. That changes
    // what is current, so it is held. Its check is not made at once: it
    // waits for a maintenance pass, or for `judge.check_after_ms`, and is
    // then shown what was said meanwhile. It is written when the check
    // agrees.
    std::fs::write(
        q.dir.path().join("more.jsonl"),
        concat!(
            r#"{"scope":"acme","source_ns":"slack/T01","external_id":"C042/1730000009.000900","profile_id":"core.chat_transcript","occurred_at":{"at":"2026-10-25T10:00:00Z","precision":"second"},"media_type":"text/plain","content":{"text":"Change of plan: big bang cutover on November 3 after all."},"parser_contract_version":"slack-export/1"}"#,
            "\n",
            r#"{"scope":"acme","source_ns":"slack/T01","external_id":"C042/1730000010.001000","profile_id":"core.chat_transcript","occurred_at":{"at":"2026-10-25T10:05:00Z","precision":"second"},"media_type":"text/plain","content":{"text":"The big bang cutover needs a write freeze from Friday."},"parser_contract_version":"slack-export/1"}"#,
            "\n",
        ),
    )
    .unwrap();
    q.ok(&["ingest", "--input", "more.jsonl"]);
    let rounds = q.ok(&["read", "run"]);
    let read = judged(&rounds);
    assert!(
        read.iter().all(|round| round["problem"].is_null()),
        "{rounds:?}"
    );
    let (first, second): (Vec<&Value>, Vec<&Value>) =
        read.iter().partition(|round| round["second_read"] == false);
    assert_eq!(
        (
            sum(&first, "judged"),
            sum(&first, "verdicts"),
            sum(&first, "held"),
            sum(&first, "groups")
        ),
        (2, 9, 1, 1),
        "{rounds:?}"
    );
    assert_eq!(sum(&first, "chains"), 0);
    assert!(second.is_empty(), "{rounds:?}");
    // The arrow waits, and nothing more is due.
    let sent = model.requests().len();
    assert!(q.ok(&["read", "run"]).is_empty());
    assert_eq!(model.requests().len(), sent);
    let status = q.ok(&["read", "status"]);
    let waiting = status
        .iter()
        .find(|line| line["work"] == "second_read")
        .unwrap_or_else(|| panic!("{status:?}"));
    assert_eq!(waiting["ready"], 1, "{status:?}");
    // A maintenance pass decides it is time.
    let due = q.ok(&["read", "checks"]);
    assert_eq!(due.len(), 1);
    assert_eq!(due[0]["checks_due"], 1, "{due:?}");
    let rounds = q.ok(&["read", "run"]);
    let second = judged(&rounds);
    assert!(
        second.iter().all(|round| round["problem"].is_null()),
        "{rounds:?}"
    );
    assert_eq!(
        (
            second.len(),
            sum(&second, "verdicts"),
            sum(&second, "chains")
        ),
        (1, 5, 1),
        "{rounds:?}"
    );
    // Asking again brings nothing forward.
    assert_eq!(q.ok(&["read", "checks"])[0]["checks_due"], 0);
    // The check was shown the two statements, the memories its first read
    // showed between them, which may be what explains the change, and
    // the message that followed.
    let requests = model.requests();
    let last: Value = serde_json::from_str(
        requests.last().unwrap()["messages"][1]["content"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        (
            last["memories"].as_array().unwrap().len() - last["new"].as_array().unwrap().len(),
            last["new"].as_array().unwrap().len()
        ),
        (5, 1)
    );

    let records = q.ok(&["export"]);
    assert_eq!(of_kind(&records, "verdict").len(), 20);
    let made = of_kind(&records, "bead");
    let chunks = of_kind(&records, "chunk");
    let text_of = |bead: &Value| {
        chunks
            .iter()
            .find(|chunk| chunk["chunk_id"] == *bead)
            .map(|chunk| chunk["text"].as_str().unwrap().to_string())
            .unwrap_or_else(|| panic!("no chunk {bead}"))
    };
    // The replacement runs from the later statement to the decision it
    // replaces, with no bead of its own.
    let edges = of_kind(&records, "edge");
    let replaces: Vec<_> = edges
        .iter()
        .filter(|edge| edge["arrow"] == "repl")
        .collect();
    assert_eq!(replaces.len(), 1);
    assert_eq!(replaces[0]["edge_type"], "leadsto");
    assert!(text_of(&replaces[0]["from_bead"]).starts_with("Change of plan"));
    assert!(text_of(&replaces[0]["to_bead"]).contains("phased cutover"));
    let group = made
        .iter()
        .find(|bead| bead["bead_kind"] == "group")
        .unwrap_or_else(|| panic!("{made:?}"));
    let members: Vec<String> = edges
        .iter()
        .filter(|edge| edge["arrow"] == "consists" && edge["from_bead"] == group["bead_id"])
        .map(|edge| text_of(&edge["to_bead"]))
        .collect();
    assert_eq!(members.len(), 2);
    assert!(members.iter().all(|text| text.contains("big bang cutover")));
    // One scope's export holds the same, since nothing here names a bead
    // of another scope, and it resumes from a change number.
    let scoped = q.ok(&["export", "--scope", "acme"]);
    assert_eq!(scoped, records);
    let after = records
        .iter()
        .rev()
        .find(|r| r["record_kind"] == "event")
        .unwrap()["seq"]
        .as_u64()
        .unwrap();
    let later = q.ok(&[
        "export",
        "--workspace",
        "demo",
        "--after",
        &after.to_string(),
    ]);
    assert!(later.iter().all(|r| r["seq"].as_u64().unwrap() > after));
    assert_eq!(of_kind(&later, "verdict").len(), 14);

    // Erasing the decision removes every verdict and name link about it.
    // The edge by which it was replaced stays, so it is not current again.
    let decision = chunks
        .iter()
        .find(|chunk| chunk["text"].as_str().unwrap().contains("phased cutover"))
        .unwrap();
    let event_id = decision["event_id"].as_str().unwrap().to_string();
    q.ok(&["erase", "--reason", "user_request", "event", &event_id]);
    let after = q.ok(&["export"]);
    let left = of_kind(&after, "verdict");
    assert_eq!(left.len(), 14, "{} verdicts are left", left.len());
    assert!(left.iter().all(|verdict| {
        verdict["earlier_bead"] != decision["chunk_id"]
            && verdict["later_bead"] != decision["chunk_id"]
    }));
    assert!(of_kind(&after, "name_link").is_empty());
    assert!(
        of_kind(&after, "edge")
            .iter()
            .any(|edge| edge["arrow"] == "repl")
    );
    assert_eq!(of_kind(&after, "erasure").len(), 1);
}

#[test]
fn a_pair_an_operator_names_is_read_by_the_command_and_answered_from_what_is_stored() {
    let model = StandIn::start();
    let destination = model.addr.to_string();
    let q = Quickstart::ready();
    // A judge that reads one bead beside the one before it, so a decision
    // and what changes it are never in one read with other talk between.
    q.configure(&format!(
        "\n[judge]\nbinding = \"local\"\ndebounce_ms = 0\nmax_new_beads = 1\nmax_window_beads = 1\nmax_conflict_beads = 0\n{}",
        model.binding()
    ));
    let said = |id: &str, at: &str, text: &str| {
        format!(
            r#"{{"scope":"acme","source_ns":"slack/T01","external_id":"{id}","profile_id":"core.chat_transcript","occurred_at":{{"at":"{at}","precision":"second"}},"media_type":"text/plain","content":{{"text":"{text}"}},"parser_contract_version":"slack-export/1"}}"#
        )
    };
    std::fs::write(
        q.dir.path().join("far.jsonl"),
        [
            said(
                "C1/1",
                "2026-10-20T15:00:00Z",
                "Billing migration: we're going with the phased cutover.",
            ),
            said("C1/2", "2026-10-22T12:00:00Z", "Lunch was good."),
            said(
                "C1/3",
                "2026-10-25T10:00:00Z",
                "Change of plan: big bang cutover on November 3 after all.",
            ),
        ]
        .join("\n"),
    )
    .unwrap();
    q.ok(&["ingest", "--input", "far.jsonl"]);
    q.ok(&["scope", "allow", "acme", "--binding", "local"]);
    let rounds = q.ok(&["read", "run"]);
    assert_eq!(sum(&judged(&rounds), "verdicts"), 2, "{rounds:?}");
    let records = q.ok(&["export"]);
    assert!(of_kind(&records, "edge").is_empty());
    let bead = |holds: &str| -> String {
        of_kind(&records, "chunk")
            .iter()
            .find(|chunk| chunk["text"].as_str().unwrap().contains(holds))
            .unwrap_or_else(|| panic!("no chunk holds {holds}"))["chunk_id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let (decision, lunch, change) = (
        bead("phased cutover"),
        bead("Lunch"),
        bead("Change of plan"),
    );
    let pair = |request: &str, bead: &str, other: &str| -> (Option<i32>, Value) {
        let output = q.run(&[
            "read",
            "pair",
            "--workspace",
            "demo",
            "--request",
            request,
            bead,
            other,
        ]);
        let mut printed = lines(&output);
        assert_eq!(printed.len(), 1, "{}", stderr(&output));
        (output.status.code(), printed.remove(0))
    };

    // The change is read beside the decision, and what it would end is
    // checked before it is written. One line says all of it.
    let sent = model.requests().len();
    let (code, line) = pair("review-1", &change, &decision);
    assert_eq!(code, Some(0), "{line}");
    assert_eq!(model.requests().len(), sent + 2);
    assert_eq!(
        (
            &line["workspace"],
            &line["request"],
            &line["bead"],
            &line["other"]
        ),
        (
            &json!("demo"),
            &json!("review-1"),
            &json!(change),
            &json!(decision)
        )
    );
    assert_eq!(
        (&line["state"], &line["final"], &line["problem"]),
        (&json!("judged"), &json!(true), &Value::Null)
    );
    let calls = line["calls"].as_array().unwrap();
    assert_eq!(
        calls
            .iter()
            .map(|call| (
                call["purpose"].as_str().unwrap(),
                call["attempt"].as_u64().unwrap(),
                call["result"].as_str().unwrap()
            ))
            .collect::<Vec<_>>(),
        [("pair_read", 1, "accepted"), ("second_read", 1, "accepted")]
    );
    assert!(calls.iter().all(|call| {
        call["input_tokens"].as_u64().is_some_and(|n| n > 0)
            && call["output_tokens"].as_u64().is_some_and(|n| n > 0)
            && call["reserved_tokens"].as_u64().is_some_and(|n| n > 0)
            && call["finished_at"].is_string()
    }));
    assert_eq!(
        line["sent"],
        json!([calls[0]["call_id"], calls[1]["call_id"]])
    );
    assert_eq!(
        line["check"],
        json!({"state": "made", "call_id": calls[1]["call_id"]})
    );
    let verdicts = line["verdicts"].as_array().unwrap();
    assert_eq!(
        verdicts
            .iter()
            .map(|verdict| (
                verdict["read_no"].as_u64().unwrap(),
                verdict["verdict"].as_str().unwrap(),
                verdict["arrow"].as_str().unwrap(),
                &verdict["call_id"]
            ))
            .collect::<Vec<_>>(),
        [
            (1, "leadsto", "repl", &calls[0]["call_id"]),
            (2, "leadsto", "repl", &calls[1]["call_id"])
        ]
    );
    assert_eq!(verdicts[0]["note"], "awaits_second_read");
    let edges = line["effects"]["edges"].as_array().unwrap();
    assert_eq!(edges.len(), 1);
    assert_eq!(
        (
            &edges[0]["arrow"],
            &edges[0]["from_bead"],
            &edges[0]["to_bead"],
            &edges[0]["call_id"]
        ),
        (
            &json!("repl"),
            &json!(change),
            &json!(decision),
            &calls[1]["call_id"]
        )
    );
    // Nothing of it is text.
    let text = line.to_string();
    assert!(
        !text.contains("cutover") && !text.contains("Billing"),
        "{text}"
    );
    // Each call showed the two beads and no other, and both went where
    // the scope allowed.
    for request in &model.requests()[sent..] {
        let shown: Value =
            serde_json::from_str(request["messages"][1]["content"].as_str().unwrap()).unwrap();
        let memories = shown["memories"].as_array().unwrap();
        assert_eq!(memories.len(), 2, "{shown}");
        assert!(
            !memories
                .iter()
                .any(|memory| memory["text"].as_str().unwrap().contains("Lunch"))
        );
    }
    assert!(!destination.is_empty());

    // What it wrote is in the export as what any read writes, under the
    // same keys: a host meets nothing here that the export does not give.
    let exported = q.ok(&["export"]);
    for record in verdicts.iter().chain(edges) {
        assert!(exported.contains(record), "{record}");
    }
    assert_eq!(of_kind(&exported, "verdict").len(), 4);

    // Asked again, the request makes no call and prints what is stored.
    let (code, again) = pair("review-1", &change, &decision);
    assert_eq!(code, Some(0));
    assert_eq!(model.requests().len(), sent + 2);
    assert_eq!(again["sent"], json!([]));
    for field in ["state", "calls", "verdicts", "check", "effects"] {
        assert_eq!(again[field], line[field], "{field}");
    }

    // The name is these two beads' for good.
    let (code, reused) = pair("review-1", &change, &lunch);
    assert_eq!(code, Some(1));
    assert_eq!(
        (&reused["state"], &reused["problem"]),
        (&json!("refused"), &json!("request_reused"))
    );
    assert!(reused.get("calls").is_none());
    // A bead, or a workspace, that is not there.
    let nowhere = "00000000-0000-4000-8000-000000000000";
    let (code, unknown) = pair("review-2", &change, nowhere);
    assert_eq!(code, Some(3));
    assert_eq!(
        (
            &unknown["state"],
            &unknown["problem"],
            &unknown["problem_bead"]
        ),
        (&json!("refused"), &json!("unknown_bead"), &json!(nowhere))
    );
    let output = q.run(&[
        "read",
        "pair",
        "--workspace",
        "elsewhere",
        "--request",
        "review-2",
        &change,
        &decision,
    ]);
    assert_eq!(output.status.code(), Some(3));
    assert_eq!(lines(&output)[0]["problem"], "unknown_workspace");
    // Something that is not an ID at all is a mistake in the command.
    let output = q.run(&[
        "read",
        "pair",
        "--workspace",
        "demo",
        "--request",
        "review-2",
        &change,
        "the decision",
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert!(lines(&output).is_empty());
    assert!(
        stderr(&output).contains("is not a bead ID"),
        "{}",
        stderr(&output)
    );

    // Without the scope's consent nothing is sent. The request is kept,
    // and decided afresh when it is asked again.
    q.ok(&["scope", "disallow", "acme", "--destination", &destination]);
    let (code, withheld) = pair("review-3", &lunch, &decision);
    assert_eq!(code, Some(1));
    assert_eq!(
        (
            &withheld["state"],
            &withheld["final"],
            &withheld["problem"],
            &withheld["sent"]
        ),
        (
            &json!("not_read"),
            &json!(false),
            &json!("no_consent"),
            &json!([])
        )
    );
    assert_eq!(withheld["calls"], json!([]));
    assert_eq!(model.requests().len(), sent + 2);
    q.ok(&["scope", "allow", "acme", "--binding", "local"]);
    let (code, read) = pair("review-3", &lunch, &decision);
    assert_eq!(code, Some(0), "{read}");
    assert_eq!(model.requests().len(), sent + 3);
    assert_eq!(
        (&read["state"], &read["check"]["state"]),
        (&json!("judged"), &json!("not_needed"))
    );
    assert_eq!(read["verdicts"][0]["verdict"], "none");

    // The work of a pair is done when its read is: nothing of it is left
    // in the queue, and no other queued work was taken.
    let status = q.ok(&["read", "status"]);
    let left = queue_of(&status, "pair_read");
    assert_eq!(
        (&left["ready"], &left["leased"], &left["failed"]),
        (&json!(0), &json!(0), &json!(0))
    );
}

#[test]
fn the_command_sends_a_named_pair_and_no_other_memory_in_its_read_or_its_check() {
    const DECISION: &str = "Billing migration: we're going with the phased cutover.";
    const GARDEN: &str = "The tomatoes need staking before the weekend.";
    const CHANGE: &str = "Change of plan: big bang cutover on November 3 after all.";
    const FERRY: &str = "The morning ferry now leaves at seven.";

    let model = StandIn::start();
    let q = Quickstart::ready();
    // Four messages stored while no judge is configured: a decision,
    // something unrelated, what changes the decision, and something
    // unrelated that follows it.
    let said = |id: &str, at: &str, text: &str| {
        format!(
            r#"{{"scope":"acme","source_ns":"slack/T01","external_id":"{id}","profile_id":"core.chat_transcript","occurred_at":{{"at":"{at}","precision":"second"}},"media_type":"text/plain","content":{{"text":"{text}"}},"parser_contract_version":"slack-export/1"}}"#
        )
    };
    std::fs::write(
        q.dir.path().join("four.jsonl"),
        [
            said("C1/1", "2026-10-20T15:00:00Z", DECISION),
            said("C1/2", "2026-10-22T12:00:00Z", GARDEN),
            said("C1/3", "2026-10-25T10:00:00Z", CHANGE),
            said("C1/4", "2026-10-25T10:05:00Z", FERRY),
        ]
        .join("\n"),
    )
    .unwrap();
    q.ok(&["ingest", "--input", "four.jsonl"]);
    // A judge with the settings a config that names none has: a check of
    // its own is shown up to twenty-four memories that followed.
    q.configure(&format!(
        "\n[judge]\nbinding = \"local\"\n{}",
        model.binding()
    ));
    q.ok(&["scope", "allow", "acme", "--binding", "local"]);
    let records = q.ok(&["export"]);
    let bead = |holds: &str| -> String {
        of_kind(&records, "chunk")
            .iter()
            .find(|chunk| chunk["text"].as_str().unwrap().contains(holds))
            .unwrap_or_else(|| panic!("no chunk holds {holds}"))["chunk_id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let (decision, change) = (bead("phased cutover"), bead("Change of plan"));

    let output = q.run(&[
        "read",
        "pair",
        "--workspace",
        "demo",
        "--request",
        "review-1",
        &change,
        &decision,
    ]);
    let printed = lines(&output);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let line = &printed[0];
    assert_eq!(
        (&line["state"], &line["check"]["state"]),
        (&json!("judged"), &json!("made"))
    );
    assert_eq!(line["sent"].as_array().unwrap().len(), 2);

    // What left the engine: two requests, the read and its check, and
    // each holds the two memories that were named and neither of the
    // others.
    let sent = model.requests();
    assert_eq!(sent.len(), 2);
    for request in &sent {
        let body = request.to_string();
        for named in [DECISION, CHANGE] {
            assert!(body.contains(named), "{named} was not sent");
        }
        for other in [GARDEN, FERRY] {
            assert!(!body.contains(other), "{other} was sent");
        }
    }
    let after = q.ok(&["export"]);
    let edges = of_kind(&after, "edge");
    assert_eq!(edges.len(), 1);
    assert_eq!(
        (
            &edges[0]["arrow"],
            &edges[0]["from_bead"],
            &edges[0]["to_bead"]
        ),
        (&json!("repl"), &json!(change), &json!(decision))
    );
}

#[test]
fn a_judge_passes_over_the_types_its_config_names_and_the_queue_leaves_them() {
    let model = StandIn::start();
    let q = Quickstart::ready();
    // A type no reader can give would pass nothing over, and is refused.
    q.configure(&model.config_with_judge("pass_over_types = [\"smalltalk\"]"));
    let refused = q.run(&["check"]);
    assert_eq!(refused.status.code(), Some(1));
    assert!(
        stderr(&refused).contains("judge.pass_over_types names `smalltalk`"),
        "{}",
        stderr(&refused)
    );

    // The stand-in reader gives every chunk a type of the vocabulary, and
    // this judge is told to pass over each of them.
    const EVERY_TYPE: &str = r#"["action", "decision", "outcome"]"#;
    let config = q.dir.path().join("core-memory.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, text.replace(r#"["smalltalk"]"#, EVERY_TYPE)).unwrap();
    let checked = q.ok(&["check"]);
    let judge = checked.iter().find_map(|line| line.get("judge")).unwrap();
    assert_eq!(
        judge["pass_over_types"],
        json!(["action", "decision", "outcome"]),
        "{judge}"
    );
    q.ok(&["scope", "allow", "acme", "--binding", "local"]);
    q.ok(&["ingest", "--input", "events.jsonl"]);

    // Every bead is settled without a call to the judge: the rounds say
    // how many were passed over and why no call was made, and the run's
    // totals count them.
    let ran = q.run(&["read", "run"]);
    assert!(ran.status.success(), "{}", stderr(&ran));
    let rounds = lines(&ran);
    let read = judged(&rounds);
    assert!(!read.is_empty(), "{rounds:?}");
    let chunks = sum(&read, "new_beads");
    assert_eq!(
        (
            sum(&read, "passed_over"),
            sum(&read, "judged"),
            sum(&read, "calls")
        ),
        (chunks, 0, 0),
        "{rounds:?}"
    );
    assert!(
        read.iter().all(|round| round["problem"] == "passed_over"),
        "{rounds:?}"
    );
    let all = totals(&ran);
    assert_eq!(
        (&all["passed_over"], &all["judged"]),
        (&json!(chunks), &json!(0)),
        "{all}"
    );
    assert!(
        model.requests().iter().all(|request| {
            request["messages"][0]["content"]
                .as_str()
                .is_some_and(|system| !system.starts_with("You judge"))
                && !request["messages"][1]["content"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("\"memories\"")
        }),
        "a judge was called"
    );
    let status = q.ok(&["read", "status"]);
    let queue = queue_of(&status, "judge");
    assert_eq!(
        (&queue["ready"], &queue["failed"]),
        (&json!(0), &json!(0)),
        "{status:?}"
    );

    // Asked to queue what no judge has read, the command leaves them: the
    // judge would pass them over again. Nothing is owed and nothing runs.
    assert_eq!(
        queue_of(&q.ok(&["read", "queue", "acme"]), "judge")["queued"],
        0
    );
    assert!(judged(&q.ok(&["read", "run"])).is_empty());

    // With the list taken out they are queued, and read.
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        text.replace(&format!("pass_over_types = {EVERY_TYPE}"), ""),
    )
    .unwrap();
    assert_eq!(
        queue_of(&q.ok(&["read", "queue", "acme"]), "judge")["queued"],
        chunks
    );
    let rounds = q.ok(&["read", "run"]);
    let read = judged(&rounds);
    assert_eq!(
        (sum(&read, "passed_over"), sum(&read, "judged")),
        (0, chunks),
        "{rounds:?}"
    );
}

#[test]
fn what_was_stored_before_a_judge_is_queued_for_it_when_asked() {
    let model = StandIn::start();
    let q = Quickstart::ready();
    q.ok(&["ingest", "--input", "events.jsonl"]);
    // No judge: a queue of beads would wait for no one, so none is made.
    let queued = q.ok(&["read", "queue", "acme"]);
    assert_eq!(
        queued.iter().map(|line| &line["work"]).collect::<Vec<_>>(),
        ["chunk_read", "tool_read"]
    );
    let none = q.run(&["read", "queue", "acme", "--reread"]);
    assert_eq!(none.status.code(), Some(1));
    assert!(stderr(&none).contains("[judge]"), "{}", stderr(&none));

    // A judge alone, with no reader of chunks: beads are judged without a
    // type.
    q.configure(&format!(
        "\n[judge]\nbinding = \"local\"\ndebounce_ms = 0\nmax_attempts = 1\n{}",
        model.binding()
    ));
    q.ok(&["scope", "allow", "acme", "--binding", "local"]);
    assert_eq!(queue_of(&q.ok(&["read", "status"]), "judge")["ready"], 0);
    assert!(q.ok(&["read", "run"]).is_empty());
    let queued = q.ok(&["read", "queue", "acme"]);
    assert_eq!(queue_of(&queued, "judge")["queued"], 4);
    assert_eq!(
        queue_of(&q.ok(&["read", "queue", "acme"]), "judge")["queued"],
        0
    );

    // The provider turns the binding down. With one attempt allowed, the
    // beads are set aside for an operator, and told to be tried again.
    // The run judges nothing more. In the next, the record of four days
    // later comes up alone: the others are still owed a judgment, so it
    // has none to be read with, and no call is made for it. They are read
    // with it once they are tried again.
    model.fail_with(401);
    let outcomes = |rounds: &[Value]| -> Vec<(Value, Value, Value)> {
        judged(rounds)
            .iter()
            .map(|round| {
                (
                    round["new_beads"].clone(),
                    round["calls"].clone(),
                    round["problem"].clone(),
                )
            })
            .collect()
    };
    assert_eq!(
        outcomes(&q.ok(&["read", "run"])),
        [(json!(3), json!(1), json!("binding_rejected"))]
    );
    assert_eq!(
        outcomes(&q.ok(&["read", "run"])),
        [(json!(1), json!(0), json!("nothing_to_compare"))]
    );
    let status = q.ok(&["read", "status"]);
    let judge = queue_of(&status, "judge");
    assert_eq!(
        (&judge["failed"], &judge["problems"]["binding_rejected"]),
        (&Value::from(3), &Value::from(3))
    );
    model.fail_with(0);
    // The chunks queued above wait for a reader that is not configured,
    // and were not set aside.
    assert_eq!(q.ok(&["read", "retry"])[0]["retried"], 3);
    let rounds = q.ok(&["read", "run"]);
    let read = judged(&rounds);
    assert_eq!(
        (
            sum(&read, "judged"),
            sum(&read, "window_beads"),
            sum(&read, "verdicts"),
            sum(&read, "names")
        ),
        (3, 1, 6, 1),
        "{rounds:?}"
    );
    let shown: Value = serde_json::from_str(
        model.requests().last().unwrap()["messages"][1]["content"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert!(
        shown["memories"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|memory| memory["id"].as_str().is_some_and(|id| id.starts_with('N')))
            .all(|memory| memory.get("type").is_none()),
        "{shown}"
    );

    // Judged by one judge, the beads are queued again only on request,
    // and only for another judge. The record that came up alone was never
    // read as new, and is queued: every pair it has was read beside the
    // others since, so it is settled again without a call.
    assert_eq!(
        queue_of(&q.ok(&["read", "queue", "acme", "--reread"]), "judge")["queued"],
        1
    );
    let rounds = q.ok(&["read", "run"]);
    let outcomes: Vec<(Value, Value)> = judged(&rounds)
        .iter()
        .map(|round| (round["calls"].clone(), round["problem"].clone()))
        .collect();
    assert_eq!(outcomes, [(json!(0), json!("nothing_to_compare"))]);
    let config = q.dir.path().join("core-memory.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, text.replace("stand-in-1", "stand-in-2")).unwrap();
    assert_eq!(
        queue_of(&q.ok(&["read", "queue", "acme"]), "judge")["queued"],
        1
    );
    assert_eq!(
        queue_of(&q.ok(&["read", "queue", "acme", "--reread"]), "judge")["queued"],
        3
    );
    let rounds = q.ok(&["read", "run"]);
    let read = judged(&rounds);
    // Its verdicts are its own. The relationship and the name link it saw
    // again are the ones that were there.
    assert_eq!(
        (
            sum(&read, "verdicts"),
            sum(&read, "edges"),
            sum(&read, "names")
        ),
        (6, 0, 0),
        "{rounds:?}"
    );
    let records = q.ok(&["export"]);
    assert_eq!(of_kind(&records, "verdict").len(), 12);
    assert_eq!(of_kind(&records, "edge").len(), 1);
    assert_eq!(of_kind(&records, "name_link").len(), 1);
}

#[cfg(unix)]
#[test]
fn the_service_judges_what_it_admits_and_still_stops_cleanly() {
    use std::io::{Read, Write};

    let model = StandIn::start();
    let q = Quickstart::ready();
    q.configure(&model.config_with_judge(""));
    q.ok(&["scope", "allow", "acme", "--binding", "local"]);
    let serving = Serving::start(&q, "shutdown_grace_ms = 2000");

    for (id, text) in [
        ("first", "We're going with the phased cutover."),
        ("second", "Agreed. Priya takes the ledger export."),
    ] {
        let body = format!(
            r#"{{"scope":"acme","source_ns":"slack/T01","external_id":"{id}","profile_id":"core.chat_transcript","media_type":"text/plain","content":{{"text":"{text}"}},"parser_contract_version":"1"}}"#
        );
        let mut stream = std::net::TcpStream::connect(serving.addr).unwrap();
        write!(
            stream,
            "POST /v1/events HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer cm_test_token\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    }

    // The judge beside the server gets to the two beads within a few
    // seconds, once their chunks were read.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let records = loop {
        let records = q.ok(&["export"]);
        if !of_kind(&records, "verdict").is_empty() || std::time::Instant::now() > deadline {
            break records;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    };
    let verdicts = of_kind(&records, "verdict");
    assert_eq!(verdicts.len(), 1, "{records:?}");
    assert_eq!(verdicts[0]["verdict"], "leadsto");
    assert_eq!(of_kind(&records, "edge").len(), 1);

    let (status, log) = serving.stop();
    assert_eq!(status.code(), Some(0), "{log}");
    assert!(!log.contains("panicked"), "{log}");
    // The log counts what the judge did. It holds nothing of what was
    // said.
    assert!(log.contains("\"judged\":{"), "{log}");
    assert!(log.contains("\"verdicts\":1"), "{log}");
    assert!(!log.contains("Priya") && !log.contains("cutover"), "{log}");
}

// ---- vectors and recall by meaning ----

#[test]
#[allow(clippy::print_stderr)]
fn chunks_are_given_vectors_and_recall_finds_them_by_meaning() {
    let model = StandIn::start();
    let destination = model.addr.to_string();
    let q = Quickstart::ready();
    q.configure(&model.config_with_embedder("batch_size = 3"));

    // The config names the embedder, and where it would send text.
    let checked = q.ok(&["check"]);
    assert!(
        checked.iter().any(|l| l["embedder"]["binding"] == "embed"
            && l["embedder"]["destination"] == destination.as_str()
            && l["embedder"]["revision"].is_string()),
        "{checked:?}"
    );

    // Admission queues every chunk for a vector, and nothing is sent yet.
    q.ok(&["ingest", "--input", "events.jsonl"]);
    let chunks = of_kind(&q.ok(&["export"]), "chunk").len();
    assert_eq!(
        queue_of(&q.ok(&["read", "status"]), "embed")["ready"],
        chunks
    );
    let put_off = q.ok(&["read", "run"]);
    assert!(
        !put_off.is_empty()
            && put_off
                .iter()
                .all(|r| r["embedded"]["problem"] == "no_consent" && r["embedded"]["calls"] == 0),
        "{put_off:?}"
    );
    assert!(model.requests().is_empty());

    // With the scope's consent to the embedder's destination, every chunk
    // gets a vector, a few to a call.
    q.ok(&["scope", "allow", "acme", "--binding", "embed"]);
    let rounds = q.ok(&["read", "run"]);
    let stored: u64 = rounds
        .iter()
        .map(|r| r["embedded"]["stored"].as_u64().unwrap())
        .sum();
    assert_eq!(stored, chunks as u64, "{rounds:?}");
    let sent = model.requests();
    assert!(sent.len() >= chunks.div_ceil(3), "{sent:?}");
    assert!(
        sent.iter().all(|request| {
            request["model"] == "stand-in-embed-1"
                && request["input"].as_array().is_some_and(|i| i.len() <= 3)
                && request.get("messages").is_none()
        }),
        "{sent:?}"
    );
    let status = q.ok(&["read", "status"]);
    assert_eq!(
        (
            &queue_of(&status, "embed")["ready"],
            &queue_of(&status, "embed")["failed"]
        ),
        (&Value::from(0), &Value::from(0))
    );
    // Every chunk has its vector, so there is nothing more to queue.
    let queued = q.ok(&["read", "queue", "acme"]);
    assert_eq!(queue_of(&queued, "embed")["queued"], 0, "{queued:?}");

    // No chunk holds all of these words, so the words alone find nothing,
    // and asked for the words only the query is sent nowhere.
    let question = ["which", "ledger", "plan", "did", "they", "pick"];
    let asked = |more: &[&str]| {
        let args: Vec<&str> = ["recall"]
            .iter()
            .chain(question.iter())
            .chain(more.iter())
            .copied()
            .collect();
        q.ok(&args).remove(0)
    };
    let embedded = model.requests().len();
    let words = asked(&["--search", "words", "--match", "all"]);
    assert_eq!(
        (&words["found"], &words["meaning"]),
        (&Value::from("no_match"), &Value::from("not_asked"))
    );
    assert_eq!(model.requests().len(), embedded);

    // A database without the `vector` extension stores vectors and cannot
    // compare them: recall says so, answers from the words, and still
    // sends the query nowhere.
    let plain = asked(&[]);
    assert_eq!(
        (&plain["found"], &plain["meaning"], &plain["words"]),
        (
            &Value::from("matched"),
            &Value::from("not_installed"),
            &Value::from("used")
        )
    );
    assert!(plain.get("compared").is_none(), "{plain}");
    assert_eq!(model.requests().len(), embedded);

    let mut owner = q.db.connect();
    let available: bool = owner
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_available_extensions WHERE name = 'vector')",
            &[],
        )
        .unwrap()
        .get(0);
    if !available {
        assert!(
            std::env::var("CORE_MEMORY_TEST_PGVECTOR").is_ok_and(|v| v != "required"),
            "this server has no `vector` extension, and the run requires it"
        );
        eprintln!("skipped: this server has no `vector` extension");
        return;
    }
    owner.batch_execute("CREATE EXTENSION vector").unwrap();

    // With it, the question finds what is about the ledger, however it is
    // worded, and each match says how it was found and how near it is.
    let found = asked(&[]);
    assert_eq!(
        (&found["found"], &found["meaning"]),
        (&Value::from("matched"), &Value::from("used")),
        "{found}"
    );
    // Every chunk that is not a tool call's has a vector, and the answer
    // says how many were compared, of how many beads searched.
    let compared = &found["compared"];
    assert!(
        compared["vectors"].as_u64().unwrap() > 0
            && compared["vectors"].as_u64() <= compared["beads"].as_u64(),
        "{found}"
    );
    let first = &found["beads"][0];
    assert_eq!(first["via"], json!("match"));
    assert!(first["by"] == "meaning" || first["by"] == "both", "{first}");
    assert!(first["distance"].as_f64().unwrap() < 0.3, "{first}");
    let text = first["chunks"][0]["text"].as_str().unwrap().to_lowercase();
    assert!(
        ["billing", "cutover", "ledger", "export", "phase"]
            .iter()
            .any(|word| text.contains(word)),
        "{text}"
    );
    // The query went to the embedder as one text.
    let sent = model.requests();
    assert_eq!(sent.len(), embedded + 1);
    assert_eq!(
        sent[embedded]["input"],
        json!(["which ledger plan did they pick"])
    );

    // An embedder that is down is asked three times, and then the answer
    // is made from the words and says so.
    model.fail_with(503);
    let down = asked(&[]);
    assert_eq!(
        (&down["found"], &down["meaning"], &down["words"]),
        (
            &Value::from("matched"),
            &Value::from("unavailable"),
            &Value::from("used")
        )
    );
    assert!(
        down["beads"]
            .as_array()
            .unwrap()
            .iter()
            .all(|bead| bead["via"] != "match" || bead["by"] == "words"),
        "{down}"
    );
    assert_eq!(model.requests().len(), embedded + 4);
    // Asked for meaning alone, it says nothing was searched.
    let only = asked(&["--search", "meaning"]);
    assert_eq!(
        (&only["found"], &only["meaning"]),
        (&Value::from("not_searched"), &Value::from("unavailable"))
    );
}

#[test]
fn recall_without_the_embedders_key_says_how_to_search_the_words() {
    let q = Quickstart::ready();
    q.configure(
        "\n[embedder]\nbinding = \"embed\"\n\n[[binding]]\nid = \"embed\"\nprovider = \"openai\"\nendpoint = \"https://api.openai.com/v1\"\nmodel = \"m\"\napi_key_env = \"CORE_MEMORY_TEST_NO_SUCH_KEY\"\n",
    );
    q.ok(&["ingest", "--input", "events.jsonl"]);
    let refused = q.run(&["recall", "Northwind"]);
    assert_eq!(refused.status.code(), Some(1));
    let said = stderr(&refused);
    assert!(
        said.contains("$CORE_MEMORY_TEST_NO_SUCH_KEY must hold the provider's API key")
            && said.contains("--search words"),
        "{said}"
    );
    // Asked for the words, the embedder is not opened and its key is not
    // missed.
    let answer = &q.ok(&["recall", "Northwind", "--search", "words"])[0];
    assert_eq!(
        (&answer["found"], &answer["meaning"]),
        (&json!("matched"), &json!("not_asked"))
    );
}

#[test]
fn an_embedder_must_name_a_provider_that_embeds() {
    let q = Quickstart::ready();
    q.configure(
        "\n[embedder]\nbinding = \"embed\"\n\n[[binding]]\nid = \"embed\"\nprovider = \"anthropic\"\nendpoint = \"https://api.anthropic.com\"\nmodel = \"m\"\nmax_output_tokens = 10\napi_key_env = \"NO_SUCH_KEY\"\n",
    );
    let refused = q.run(&["check"]);
    assert_eq!(refused.status.code(), Some(1));
    assert!(
        stderr(&refused).contains("an embedder's provider must be `openai` or `openai-compatible`"),
        "{}",
        stderr(&refused)
    );
}

/// A local responder that takes requests in and never answers. It keeps
/// what a gateway's record would: the ID each request carried under
/// `x-client-request-id`.
struct Silent {
    addr: std::net::SocketAddr,
    carried: std::sync::Arc<std::sync::Mutex<Vec<Option<String>>>>,
    taken_in: std::sync::mpsc::Receiver<()>,
}

impl Silent {
    fn start() -> Self {
        use std::io::{BufRead, Read};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let carried = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (tell, taken_in) = std::sync::mpsc::channel();
        let record = carried.clone();
        std::thread::spawn(move || {
            // Connections are kept, so that none is answered or closed
            // from this side.
            let mut kept = Vec::new();
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let (mut length, mut id) = (0usize, None);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse().unwrap_or(0);
                        } else if name.eq_ignore_ascii_case("x-client-request-id") {
                            id = Some(value.trim().to_string());
                        }
                    }
                }
                let mut body = vec![0u8; length];
                if reader.read_exact(&mut body).is_err() {
                    continue;
                }
                record.lock().unwrap().push(id);
                let _ = tell.send(());
                kept.push(stream);
            }
        });
        Self {
            addr,
            carried,
            taken_in,
        }
    }

    fn carried(&self) -> Vec<Option<String>> {
        self.carried.lock().unwrap().clone()
    }
}

#[test]
fn a_call_whose_worker_was_killed_is_shown_open_and_resolved_from_the_record_of_its_id() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let model = Silent::start();
    let q = Quickstart::ready();
    // A judge whose calls carry their IDs. Its lease is the shortest a
    // two-second timeout allows, so the test waits for it only once.
    q.configure(&format!(
        "\n[judge]\nbinding = \"local\"\ndebounce_ms = 0\nlease_ms = 14000\n\n[[binding]]\nid = \"local\"\nprovider = \"openai-compatible\"\nendpoint = \"http://{}/v1\"\nmodel = \"stand-in-1\"\nmax_output_tokens = 512\ntimeout_ms = 2000\nrequest_id_header = \"x-client-request-id\"\n",
        model.addr
    ));
    let said = |id: &str, at: &str, text: &str| {
        format!(
            r#"{{"scope":"acme","source_ns":"slack/T01","external_id":"{id}","profile_id":"core.chat_transcript","occurred_at":{{"at":"{at}","precision":"second"}},"media_type":"text/plain","content":{{"text":"{text}"}},"parser_contract_version":"slack-export/1"}}"#
        )
    };
    std::fs::write(
        q.dir.path().join("two.jsonl"),
        [
            said("C1/1", "2026-10-20T15:00:00Z", "The launch is on Thursday."),
            said(
                "C1/2",
                "2026-10-25T10:00:00Z",
                "The launch moves to Friday.",
            ),
        ]
        .join("\n"),
    )
    .unwrap();
    q.ok(&["ingest", "--input", "two.jsonl"]);
    q.ok(&["scope", "allow", "acme", "--binding", "local"]);
    // `check` says which bindings' calls carry their IDs.
    let checked = q.ok(&["check"]);
    assert!(
        checked
            .iter()
            .any(|l| l["binding"] == "local" && l["request_id_header"] == "x-client-request-id"),
        "{checked:?}"
    );
    let records = q.ok(&["export"]);
    let bead = |holds: &str| -> String {
        of_kind(&records, "chunk")
            .iter()
            .find(|chunk| chunk["text"].as_str().unwrap().contains(holds))
            .unwrap_or_else(|| panic!("no chunk holds {holds}"))["chunk_id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let (thursday, friday) = (bead("Thursday"), bead("Friday"));
    let pair = ["read", "pair", "--workspace", "demo", "--request", "r-1"];

    // A worker is asked to read the pair. The responder takes its request
    // in, and the worker is killed before any reply.
    let mut worker = Command::new(env!("CARGO_BIN_EXE_core-memory"))
        .args(pair)
        .args([&friday, &thursday])
        .current_dir(q.dir.path())
        .env("CORE_MEMORY_DATABASE_URL", &q.db.url)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    model
        .taken_in
        .recv_timeout(Duration::from_secs(60))
        .expect("the request");
    worker.kill().unwrap();
    worker.wait().unwrap();

    // One line for the call: permitted, with what it reserved, and nothing
    // of how it ended. While its lease runs it is being made as far as
    // anyone can tell, and no finding is taken.
    let call = |args: &[&str]| -> (Option<i32>, Vec<Value>) {
        let output = q.run(args);
        (output.status.code(), lines(&output))
    };
    let (code, open) = call(&["call", "open", "--workspace", "demo"]);
    assert_eq!((code, open.len()), (Some(0), 1), "{open:?}");
    let shown = &open[0];
    assert_eq!(
        (
            &shown["purpose"],
            &shown["attempt"],
            &shown["effective"],
            &shown["open"],
            &shown["resolvable"],
            &shown["request_id_header"]
        ),
        (
            &json!("pair_read"),
            &json!(1),
            &json!("in_flight"),
            &json!(true),
            &json!(true),
            &json!("x-client-request-id")
        )
    );
    assert!(shown["reserved_tokens"].as_u64().is_some_and(|n| n > 0));
    for unknown in ["result", "input_tokens", "output_tokens", "finished_at"] {
        assert!(shown[unknown].is_null(), "{unknown}: {shown}");
    }
    assert!(shown["resolution"].is_null());
    let id = shown["call_id"].as_str().unwrap().to_string();
    let (binding_rev, destination) = (
        shown["binding_rev"].as_str().unwrap().to_string(),
        shown["destination"].as_str().unwrap().to_string(),
    );
    assert_eq!(destination, model.addr.to_string());
    // The responder's record holds one request, and it carried this ID.
    assert_eq!(model.carried(), [Some(id.clone())]);
    let resolve = |finding: &str, attempt: &str, reference: &str, id: &str| {
        call(&[
            "call",
            "resolve",
            "--workspace",
            "demo",
            "--purpose",
            "pair_read",
            "--binding-rev",
            &binding_rev,
            "--destination",
            &destination,
            "--attempt",
            attempt,
            "--finding",
            finding,
            "--evidence",
            "gateway_record",
            "--reference",
            reference,
            id,
        ])
    };
    let answered = |answer: &(Option<i32>, Vec<Value>)| -> (Option<i32>, String) {
        assert_eq!(answer.1.len(), 1, "{answer:?}");
        (
            answer.0,
            answer.1[0]["result"].as_str().unwrap().to_string(),
        )
    };
    let early = resolve("processed", "1", "gateway-log:0001", &id);
    assert_eq!(answered(&early), (Some(75), "in_flight".to_string()));

    // The lease runs out. Nobody has accounted for the call, and the
    // request it was made for is not read again.
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let (_, shown) = call(&["call", "show", "--workspace", "demo", &id]);
        if shown[0]["effective"] == "unresolved" {
            break;
        }
        assert!(Instant::now() < deadline, "the lease did not run out");
        std::thread::sleep(Duration::from_millis(250));
    }
    let again = q.run(&[
        "read",
        "pair",
        "--workspace",
        "demo",
        "--request",
        "r-1",
        &friday,
        &thursday,
    ]);
    let asked = lines(&again);
    assert_eq!(asked[0]["state"], "in_doubt", "{asked:?}");
    assert_eq!(model.carried().len(), 1);

    // Evidence about another permit is not taken for this one, and a call
    // the workspace does not have is not found.
    let wrong = resolve("processed", "2", "gateway-log:0001", &id);
    assert_eq!(answered(&wrong), (Some(1), "not_this_call".to_string()));
    let missing = resolve(
        "processed",
        "1",
        "gateway-log:0001",
        "00000000-0000-4000-8000-000000000001",
    );
    assert_eq!(answered(&missing), (Some(3), "unknown_call".to_string()));
    let (code, none) = call(&[
        "call",
        "show",
        "--workspace",
        "demo",
        "00000000-0000-4000-8000-000000000001",
    ]);
    assert_eq!(
        (code, &none[0]["result"]),
        (Some(3), &json!("unknown_call"))
    );

    // What the record shows is given, and given again after an answer
    // that was lost. A finding that says otherwise is refused.
    let first = resolve("processed", "1", "gateway-log:0001", &id);
    assert_eq!(answered(&first), (Some(0), "resolved".to_string()));
    let repeat = resolve("processed", "1", "gateway-log:0001", &id);
    assert_eq!(answered(&repeat), (Some(0), "unchanged".to_string()));
    let contrary = resolve("not_processed", "1", "gateway-log:0001", &id);
    assert_eq!(answered(&contrary), (Some(1), "conflicts".to_string()));

    // Read back by its ID, the call has what was found beside how it
    // ended, which is still nothing, and the outcome that follows. What
    // it reserved is as it was, and what it used is not made up.
    let (code, after) = call(&["call", "show", "--workspace", "demo", &id]);
    assert_eq!(code, Some(0));
    let after = &after[0];
    assert_eq!(
        (&after["effective"], &after["open"], &after["result"]),
        (&json!("processed"), &json!(false), &Value::Null)
    );
    assert_eq!(
        (
            &after["resolution"]["finding"],
            &after["resolution"]["evidence"],
            &after["resolution"]["reference"],
            &after["resolution"]["actor"]
        ),
        (
            &json!("processed"),
            &json!("gateway_record"),
            &json!("gateway-log:0001"),
            &json!("operator")
        )
    );
    assert!(after["resolution"]["resolved_at"].is_string());
    assert_eq!(after["reserved_tokens"], shown["reserved_tokens"]);
    assert!(after["input_tokens"].is_null() && after["output_tokens"].is_null());
    assert_eq!(
        after["work"],
        json!({"ready": 0, "held": 0, "lapsed": 0, "failed": 0})
    );
    // Nothing of it is text, and no call is open.
    let text = after.to_string();
    assert!(
        !text.contains("launch") && !text.contains("Friday"),
        "{text}"
    );
    let (code, open) = call(&["call", "open", "--workspace", "demo"]);
    assert_eq!((code, open.len()), (Some(0), 0));

    // No call was made because of any of it, and nothing was judged.
    assert_eq!(model.carried().len(), 1);
    let records = q.ok(&["export"]);
    assert!(of_kind(&records, "verdict").is_empty());
    assert!(of_kind(&records, "edge").is_empty());
}

/// What follows an export, built as the guide's "Following what is stored"
/// tells a consumer to be built. It knows the records and nothing of the
/// engine's tables.
#[derive(Clone, Debug, Default)]
struct Follower {
    /// Every record it holds, by its key.
    held: std::collections::BTreeMap<String, Value>,
    /// The last change number it took in whole. It asks for what came
    /// after this.
    acknowledged: u64,
    /// The IDs of erased events and of what was theirs. Nothing of them is
    /// taken again.
    gone: std::collections::BTreeSet<String>,
    /// How many records it was handed that it already held.
    repeats: usize,
    /// Whether it follows the export of one scope. That export leaves out
    /// a member that joined a group from another scope, so its follower
    /// cannot tell when a group's last member went.
    one_scope: bool,
}

impl Follower {
    /// A follower of one scope's export.
    fn of_one_scope() -> Follower {
        Follower {
            one_scope: true,
            ..Follower::default()
        }
    }

    /// Takes records in the order they were written, as far as they go.
    fn take(&mut self, records: &[Value]) {
        let mut records = records.iter();
        while let Some(record) = records.next() {
            let kind = record["record_kind"].as_str().unwrap();
            assert_ne!(kind, "chunk", "a chunk came with no event before it");
            if kind == "event" {
                // An event is whole only with every chunk it counts. One
                // that was cut short is not kept and its number is not
                // acknowledged, so it is asked for again.
                let count = record["chunk_count"].as_u64().unwrap() as usize;
                let chunks: Vec<&Value> = records.by_ref().take(count).collect();
                assert!(
                    chunks.iter().all(|chunk| chunk["record_kind"] == "chunk"
                        && chunk["event_id"] == record["event_id"]),
                    "an event's chunks follow it"
                );
                if chunks.len() < count {
                    break;
                }
                self.keep(record);
                for chunk in chunks {
                    self.keep(chunk);
                }
            } else {
                if kind == "erasure" {
                    self.erase(record["event_id"].as_str().unwrap());
                }
                self.keep(record);
            }
            self.acknowledged = self.acknowledged.max(record["seq"].as_u64().unwrap());
        }
        self.settle();
    }

    /// Keeps a record under its key, unless it is of something erased or
    /// names something that is not held.
    fn keep(&mut self, record: &Value) {
        let id = |field: &str| record[field].as_str().unwrap().to_string();
        let kept = match record["record_kind"].as_str().unwrap() {
            "event" => !self.gone.contains(&id("event_id")),
            "chunk" => {
                let erased = self.gone.contains(&id("event_id"));
                if erased {
                    self.gone.insert(id("chunk_id"));
                }
                !erased
            }
            "chunk_read" => self.held.contains_key(&format!("chunk:{}", id("chunk_id"))),
            "tool_outcome" => self.held.contains_key(&format!("event:{}", id("event_id"))),
            "verdict" => self.holds_bead(&id("earlier_bead")) && self.holds_bead(&id("later_bead")),
            "name_link" => self.holds_bead(&id("a_bead")) && self.holds_bead(&id("b_bead")),
            "bead" => !self.gone.contains(&id("bead_id")),
            // IDs and nothing else: kept whatever became of what they name.
            "edge" | "revision" | "erasure" => true,
            other => panic!("a record of a kind that is not known: `{other}`"),
        };
        if !kept {
            return;
        }
        let key = id("record_key");
        match self.held.get(&key) {
            Some(held) => {
                assert_eq!(held, record, "`{key}` named two records");
                self.repeats += 1;
            }
            None => {
                self.held.insert(key, record.clone());
            }
        }
    }

    /// A bead is a chunk, a tool call's event, or a group a judge made.
    fn holds_bead(&self, bead: &str) -> bool {
        ["chunk", "event", "bead"]
            .iter()
            .any(|kind| self.held.contains_key(&format!("{kind}:{bead}")))
    }

    /// Removes an erased event: its record, its chunks, what a model read
    /// in them and what a judge said of them. Its ID is kept, and theirs.
    fn erase(&mut self, event_id: &str) {
        let mut gone: std::collections::BTreeSet<String> = [event_id.to_string()].into();
        for record in self.held.values() {
            if record["record_kind"] == "chunk" && record["event_id"] == event_id {
                gone.insert(record["chunk_id"].as_str().unwrap().to_string());
            }
        }
        self.held.retain(|_, record| {
            let of = |field: &str| record[field].as_str().is_some_and(|id| gone.contains(id));
            match record["record_kind"].as_str().unwrap() {
                "event" | "chunk" | "tool_outcome" => !of("event_id"),
                "chunk_read" => !of("chunk_id"),
                "verdict" => !(of("earlier_bead") || of("later_bead")),
                "name_link" => !(of("a_bead") || of("b_bead")),
                _ => true,
            }
        });
        self.gone.extend(gone);
    }

    /// A group is its members: one whose members are all gone goes too.
    /// Only a follower of the whole workspace is shown them all. One that
    /// follows a scope keeps a group whatever became of those it was shown.
    fn settle(&mut self) {
        if self.one_scope {
            return;
        }
        let groups: Vec<String> = of_kind_held(&self.held, "bead")
            .map(|bead| bead["bead_id"].as_str().unwrap().to_string())
            .collect();
        for group in groups {
            let members: Vec<&str> = of_kind_held(&self.held, "edge")
                .filter(|edge| edge["arrow"] == "consists" && edge["from_bead"] == group.as_str())
                .map(|edge| edge["to_bead"].as_str().unwrap())
                .collect();
            if !members.is_empty() && members.iter().all(|member| self.gone.contains(*member)) {
                self.held.remove(&format!("bead:{group}"));
                self.gone.insert(group);
            }
        }
    }

    /// The kinds of the records it holds, with how many of each.
    fn kinds(&self) -> std::collections::BTreeMap<String, usize> {
        let mut kinds = std::collections::BTreeMap::new();
        for record in self.held.values() {
            *kinds
                .entry(record["record_kind"].as_str().unwrap().to_string())
                .or_default() += 1;
        }
        kinds
    }
}

fn of_kind_held<'a>(
    held: &'a std::collections::BTreeMap<String, Value>,
    kind: &'a str,
) -> impl Iterator<Item = &'a Value> {
    held.values()
        .filter(move |record| record["record_kind"] == kind)
}

/// The records of an export by their keys. A key names one record.
fn by_key(records: &[Value]) -> std::collections::BTreeMap<String, Value> {
    let mut keyed = std::collections::BTreeMap::new();
    for record in records {
        let key = record["record_key"].as_str().unwrap().to_string();
        assert!(
            keyed.insert(key.clone(), record.clone()).is_none(),
            "{key} was exported twice"
        );
    }
    keyed
}

/// A follower that was handed a whole export, and that export by its keys.
fn rebuilt(q: &Quickstart) -> Follower {
    let all = q.ok(&["export", "--workspace", "demo"]);
    let mut follower = Follower::default();
    follower.take(&all);
    assert_eq!(follower.held, by_key(&all), "a whole export is kept whole");
    follower
}

fn put(q: &Quickstart, file: &str, events: &[Value]) {
    let lines: String = events.iter().map(|event| format!("{event}\n")).collect();
    std::fs::write(q.dir.path().join(file), lines).unwrap();
}

fn count(q: &Quickstart, sql: &str) -> i64 {
    q.db.connect().query_one(sql, &[]).unwrap().get(0)
}

/// A store for the tests of following an export: the quickstart's four
/// events, a note that is cut into several chunks, and a message in a
/// second scope of the same workspace. A reader and a judge are configured
/// and neither scope has allowed their model yet.
fn followed() -> (StandIn, Quickstart) {
    let model = StandIn::start();
    let q = Quickstart::ready();
    q.configure(&format!(
        "\n[[profile]]\nid = \"acme.notes\"\nrev = 1\nsource_type = \"document\"\ncontent = \"text\"\nchunker = {{ id = \"text.structural\", rev = 1, max = 48 }}\n{}",
        model.config_with_judge("")
    ));
    q.ok(&["scope", "add", "beta", "--workspace", "demo"]);
    put(
        &q,
        "note.jsonl",
        &[json!({
            "scope": "acme", "source_ns": "docs/wiki", "external_id": "export-runbook",
            "profile_id": "acme.notes",
            "occurred_at": {"at": "2026-10-22T09:00:00Z", "precision": "second"},
            "media_type": "text/plain",
            "content": {"text": "Runbook for the ledger export.\n\nStep one: pause the nightly job.\n\nStep two: run the export by hand.\n\nStep three: check that the row counts match."},
            "parser_contract_version": "wiki/1",
        })],
    );
    put(
        &q,
        "beta.jsonl",
        &[json!({
            "scope": "beta", "source_ns": "slack/T02", "external_id": "C900/1730000003.000300",
            "profile_id": "core.chat_transcript",
            "occurred_at": {"at": "2026-10-20T15:10:00Z", "precision": "second"},
            "media_type": "text/plain",
            "content": {"text": "Agreed on our side too."},
            "parser_contract_version": "slack-export/1",
        })],
    );
    for file in ["events.jsonl", "note.jsonl", "beta.jsonl"] {
        let outcomes = q.ok(&["ingest", "--input", file]);
        assert!(
            outcomes
                .iter()
                .all(|o| o["result"]["outcome"] == "accepted"),
            "{outcomes:?}"
        );
    }
    (model, q)
}

/// Runs everything that is due and fails if any of it had a problem.
fn run_reads(q: &Quickstart) -> Vec<Value> {
    let rounds = q.ok(&["read", "run"]);
    for round in &rounds {
        for part in round.as_object().unwrap().values() {
            assert!(part["problem"].is_null(), "{rounds:?}");
        }
    }
    rounds
}

/// Has every chunk read and every bead judged, then stores what brings
/// the other kinds of record: a change of plan, whose replacement of the
/// decision is held and then written by its check; a second message about
/// the new plan, which is one memory with the first; and an edit of the
/// CRM record by its source.
fn judge_everything(q: &Quickstart) {
    for scope in ["acme", "beta"] {
        q.ok(&["scope", "allow", scope, "--binding", "local"]);
    }
    run_reads(q);
    put(
        q,
        "more.jsonl",
        &[
            json!({
                "scope": "acme", "source_ns": "slack/T01", "external_id": "C042/1730000009.000900",
                "profile_id": "core.chat_transcript",
                "occurred_at": {"at": "2026-10-25T10:00:00Z", "precision": "second"},
                "media_type": "text/plain",
                "content": {"text": "Change of plan: big bang cutover on November 3 after all."},
                "parser_contract_version": "slack-export/1",
            }),
            json!({
                "scope": "acme", "source_ns": "slack/T01", "external_id": "C042/1730000010.001000",
                "profile_id": "core.chat_transcript",
                "occurred_at": {"at": "2026-10-25T10:05:00Z", "precision": "second"},
                "media_type": "text/plain",
                "content": {"text": "The big bang cutover needs a write freeze from Friday."},
                "parser_contract_version": "slack-export/1",
            }),
        ],
    );
    q.ok(&["ingest", "--input", "more.jsonl"]);
    let held: u64 = judged(&run_reads(q))
        .iter()
        .map(|round| round["held"].as_u64().unwrap())
        .sum();
    assert_eq!(held, 1);
    assert_eq!(q.ok(&["read", "checks"])[0]["checks_due"], 1);
    let written: u64 = judged(&run_reads(q))
        .iter()
        .map(|round| round["chains"].as_u64().unwrap())
        .sum();
    assert_eq!(written, 1);

    // The CRM record again, with another amount and no revision of its
    // source's: the profile says the record is edited in place.
    let events = std::fs::read_to_string(q.dir.path().join("events.jsonl")).unwrap();
    let mut edit: Value = events
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|event| event["profile_id"] == "acme.crm")
        .unwrap();
    edit["content"]["json"]["Amount"] = json!(52000);
    edit["occurred_at"]["at"] = json!("2026-10-26T09:00:00Z");
    put(q, "edit.jsonl", &[edit]);
    let outcomes = q.ok(&["ingest", "--input", "edit.jsonl"]);
    assert_eq!(outcomes[0]["result"]["outcome"], "accepted", "{outcomes:?}");
    run_reads(q);
}

/// The change numbers of the records that carry one, in the order given.
fn seqs(records: &[Value]) -> Vec<u64> {
    records
        .iter()
        .filter_map(|record| record["seq"].as_u64())
        .collect()
}

#[test]
fn an_export_cut_off_inside_an_event_is_resumed_with_no_gap_and_no_repeat() {
    let (model, q) = followed();

    // Six events and their chunks. The note has four chunks, and the
    // stream stops after the third: the follower's process died there.
    let first = q.ok(&["export", "--workspace", "demo"]);
    let note = first
        .iter()
        .position(|record| record["key"]["external_id"] == "export-runbook")
        .unwrap();
    let chunks = first[note]["chunk_count"].as_u64().unwrap() as usize;
    assert_eq!(chunks, 4);
    // A chunk has a key of its own and no place in the order of its own:
    // its place is its event's.
    for chunk in &first[note + 1..=note + chunks] {
        assert_eq!(chunk["record_kind"], "chunk");
        assert!(chunk.get("seq").is_none(), "{chunk}");
        assert_eq!(
            chunk["record_key"],
            format!("chunk:{}", chunk["chunk_id"].as_str().unwrap())
        );
    }
    let mut follower = Follower::default();
    follower.take(&first[..note + chunks]);
    // Nothing of the note is kept, and the last number it acknowledged is
    // that of the event before.
    let before = seqs(&first[..note]).pop().unwrap();
    assert_eq!(follower.acknowledged, before);
    assert_eq!(follower.held, by_key(&first[..note]));

    // It starts again and asks for what came after that number. The note
    // comes whole, and with what followed it the follower holds what the
    // first export held.
    let after = follower.acknowledged.to_string();
    let resumed = q.ok(&["export", "--workspace", "demo", "--after", &after]);
    assert_eq!(resumed[0], first[note]);
    follower.take(&resumed);
    assert_eq!(follower.held, by_key(&first));
    assert_eq!(follower.repeats, 0);

    // Later, models read every chunk and a judge every bead, an arrow is
    // held and then written, and a source edits a record. All of it comes
    // after the number the follower holds, the reads and judgments of the
    // first events included: a row's number is when it was written, not
    // when what it is about was.
    judge_everything(&q);
    let calls = model.requests().len();
    let receipts = count(&q, "SELECT count(*) FROM core_memory.outbound_calls");
    assert!(calls > 0 && receipts > 0);
    let after = follower.acknowledged.to_string();
    let later = q.ok(&["export", "--workspace", "demo", "--after", &after]);
    assert!(seqs(&later).iter().all(|seq| *seq > follower.acknowledged));
    follower.take(&later);
    assert_eq!(
        follower.kinds().keys().collect::<Vec<_>>(),
        [
            "bead",
            "chunk",
            "chunk_read",
            "edge",
            "event",
            "name_link",
            "revision",
            "verdict"
        ]
    );
    assert_eq!(follower.repeats, 0);

    // It holds what a follower built from one whole export holds, record
    // for record: nothing was skipped and nothing is there twice.
    let whole = rebuilt(&q);
    assert_eq!(follower.held, whole.held);
    assert_eq!(follower.acknowledged, whole.acknowledged);
    // The number it holds is the one the command prints as its last, for
    // whoever keeps the output and not the records.
    let printed = q.run(&["export", "--workspace", "demo"]);
    let said: Value = serde_json::from_str(stderr(&printed).lines().last().unwrap()).unwrap();
    assert_eq!(said["exported"]["last_seq"]["demo"], follower.acknowledged);

    // Every page delivered again changes nothing. Each record is the one
    // already held under its key.
    for page in [&first, &resumed, &later] {
        follower.take(page);
    }
    assert_eq!(follower.held, whole.held);
    assert_eq!(follower.repeats, first.len() + resumed.len() + later.len());
    assert_eq!(follower.acknowledged, whole.acknowledged);

    // None of this asked a model for anything. An export reads, and so
    // does a follower. Nothing is due, so a run of the readers and the
    // judge sends nothing either.
    assert!(q.ok(&["read", "run"]).is_empty());
    assert_eq!(model.requests().len(), calls);
    assert_eq!(
        count(&q, "SELECT count(*) FROM core_memory.outbound_calls"),
        receipts
    );
    assert_eq!(rebuilt(&q).held, whole.held);
}

#[test]
fn an_erasure_reaches_a_follower_in_whatever_order_its_records_come() {
    let (model, q) = followed();
    judge_everything(&q);
    let calls = model.requests().len();
    let before = q.ok(&["export", "--workspace", "demo"]);
    let mut follower = Follower::default();
    follower.take(&before);
    // A copy of what it holds now, as a backup would keep it.
    let backup = follower.clone();
    let event_of = |words: &str| -> (String, String) {
        let chunk = of_kind(&before, "chunk")
            .into_iter()
            .find(|chunk| chunk["text"].as_str().unwrap().contains(words))
            .unwrap();
        (
            chunk["event_id"].as_str().unwrap().to_string(),
            chunk["chunk_id"].as_str().unwrap().to_string(),
        )
    };
    // Erases an event and hands the follower what the export then adds.
    let erase = |follower: &mut Follower, event: &str| -> Vec<Value> {
        q.ok(&["erase", "--reason", "user_request", "event", event]);
        let after = follower.acknowledged.to_string();
        let page = q.ok(&["export", "--workspace", "demo", "--after", &after]);
        // The one thing an erasure adds is the record that says so.
        assert_eq!(page.len(), 1, "{page:?}");
        assert_eq!(page[0]["record_key"], format!("erasure:{event}"));
        follower.take(&page);
        page
    };

    // The decision is erased: what the plan was, which a later message
    // replaced, another followed from, and one in the other scope agreed
    // with.
    let (decision, decision_bead) = event_of("phased cutover");
    let mut pages = vec![erase(&mut follower, &decision)];
    let whole = rebuilt(&q);
    assert_eq!(follower.held, whole.held);
    // Its text went, with what was read in it and every verdict and name
    // link it was part of.
    assert!(
        follower
            .held
            .values()
            .all(|record| !record.to_string().contains("phased cutover"))
    );
    let lost: std::collections::BTreeSet<&str> = backup
        .held
        .iter()
        .filter(|(key, _)| !follower.held.contains_key(*key))
        .map(|(_, record)| record["record_kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        lost.into_iter().collect::<Vec<_>>(),
        ["chunk", "chunk_read", "event", "name_link", "verdict"]
    );
    // Its edges stayed, as IDs: the arrow that replaced it among them, so
    // nothing takes it for current again.
    let edges = |follower: &Follower| -> Vec<Value> {
        of_kind_held(&follower.held, "edge").cloned().collect()
    };
    assert_eq!(edges(&follower), edges(&backup));
    let about: Vec<&str> = of_kind_held(&follower.held, "edge")
        .filter(|edge| edge.to_string().contains(&decision_bead))
        .map(|edge| edge["arrow"].as_str().unwrap())
        .collect();
    assert_eq!(about.len(), 3, "{about:?}");
    assert!(about.contains(&"repl"));

    // Records from before the erasure, delivered again, bring nothing
    // back: the erased event's ID is refused for good.
    follower.take(&before);
    assert_eq!(follower.held, whole.held);
    // A follower that was told of the erasure before it was handed the
    // records the erasure is about never keeps them.
    let mut out_of_order = Follower::default();
    out_of_order.take(&pages[0]);
    out_of_order.take(&before);
    assert_eq!(out_of_order.held, whole.held);

    // The two messages about the new plan are one memory, and a judge
    // made a group of them. Without the first the group still has a
    // member. Without both it is gone.
    let group = |follower: &Follower| of_kind_held(&follower.held, "bead").count();
    assert_eq!(group(&follower), 1);
    let (change, _) = event_of("Change of plan:");
    let (freeze, _) = event_of("write freeze");
    pages.push(erase(&mut follower, &change));
    assert_eq!(group(&follower), 1);
    assert_eq!(follower.held, rebuilt(&q).held);
    pages.push(erase(&mut follower, &freeze));
    assert_eq!(group(&follower), 0);
    let whole = rebuilt(&q);
    assert_eq!(follower.held, whole.held);
    assert_eq!(
        of_kind_held(&whole.held, "erasure").count(),
        3,
        "{:?}",
        whole.kinds()
    );

    // The backup is put back: it holds all three messages again. Reading
    // on from the number it had acknowledged takes them out.
    let mut restored = backup.clone();
    assert!(
        restored
            .held
            .values()
            .any(|record| record.to_string().contains("phased cutover"))
    );
    let after = restored.acknowledged.to_string();
    restored.take(&q.ok(&["export", "--workspace", "demo", "--after", &after]));
    assert_eq!(restored.held, whole.held);
    // And the three erasures first, newest first, then everything older.
    let mut backwards = Follower::default();
    for page in pages.iter().rev() {
        backwards.take(page);
    }
    backwards.take(&before);
    assert_eq!(backwards.held, whole.held);

    // No model was asked for any of it.
    assert!(q.ok(&["read", "run"]).is_empty());
    assert_eq!(model.requests().len(), calls);
}

#[test]
fn the_export_of_one_scope_leaves_out_what_crosses_scopes() {
    let (_model, q) = followed();
    judge_everything(&q);
    let all = q.ok(&["export", "--workspace", "demo"]);
    let keyed = by_key(&all);
    let acme = q.ok(&["export", "--scope", "acme"]);
    let beta = q.ok(&["export", "--scope", "beta"]);

    // Each is part of the whole, record for record, and a follower of
    // one scope keeps all of it: nothing in it names what it leaves out.
    for record in acme.iter().chain(&beta) {
        assert_eq!(
            keyed.get(record["record_key"].as_str().unwrap()),
            Some(record)
        );
    }
    for scoped in [&acme, &beta] {
        let mut follower = Follower::of_one_scope();
        follower.take(scoped);
        assert_eq!(follower.held, by_key(scoped));
    }
    // The second scope holds one message, and its export is that event,
    // its chunk and what a model read in it.
    assert_eq!(
        beta.iter()
            .map(|record| record["record_kind"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["event", "chunk", "chunk_read"]
    );
    let beta_bead = beta[1]["chunk_id"].as_str().unwrap();

    // The judge read the scopes together. It compared that message with
    // those of the first scope and gave it an arrow from the decision.
    // Those records are in neither scope's export: reading one needs
    // leave to read both of its ends.
    let own: std::collections::BTreeSet<&str> = acme
        .iter()
        .chain(&beta)
        .map(|record| record["record_key"].as_str().unwrap())
        .collect();
    let crossing: Vec<&Value> = all
        .iter()
        .filter(|record| !own.contains(record["record_key"].as_str().unwrap()))
        .collect();
    let kinds: std::collections::BTreeSet<&str> = crossing
        .iter()
        .map(|record| record["record_kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds.into_iter().collect::<Vec<_>>(), ["edge", "verdict"]);
    assert_eq!(
        of_kind(&all, "edge").len() - of_kind(&acme, "edge").len(),
        1
    );
    for record in &crossing {
        assert!(record.to_string().contains(beta_bead), "{record}");
        if record["record_kind"] == "verdict" {
            assert_ne!(record["earlier_scope"], record["later_scope"]);
        }
    }
    // Nothing in the first scope's export names the other scope's bead.
    assert!(
        acme.iter()
            .all(|record| !record.to_string().contains(beta_bead))
    );

    // The numbers are the workspace's. One scope's have gaps where the
    // other's rows and the crossing ones were written.
    let (numbers, every) = (seqs(&acme), seqs(&all));
    assert!(numbers.len() < every.len());
    let gap = *every
        .iter()
        .find(|seq| **seq > numbers[0] && !numbers.contains(seq))
        .unwrap();
    // Resuming from a number that is not the scope's own gives what the
    // scope holds after it and misses nothing.
    let rest = q.ok(&["export", "--scope", "acme", "--after", &gap.to_string()]);
    let from = acme
        .iter()
        .position(|record| record["seq"].as_u64().is_some_and(|seq| seq > gap))
        .unwrap();
    assert_eq!(rest, acme[from..]);
}

#[test]
fn a_follower_of_one_scope_keeps_a_group_whose_other_members_it_is_not_shown() {
    let (model, q) = followed();
    judge_everything(&q);
    // The two messages about the new plan are one memory, and both are the
    // first scope's. A message of the second scope says the same within
    // the day, and the judge puts it with them.
    put(
        &q,
        "joins.jsonl",
        &[json!({
            "scope": "beta", "source_ns": "slack/T02", "external_id": "C900/1730000011.001100",
            "profile_id": "core.chat_transcript",
            "occurred_at": {"at": "2026-10-25T10:20:00Z", "precision": "second"},
            "media_type": "text/plain",
            "content": {"text": "Ready for the big bang cutover on our side."},
            "parser_contract_version": "slack-export/1",
        })],
    );
    q.ok(&["ingest", "--input", "joins.jsonl"]);
    run_reads(&q);
    let calls = model.requests().len();

    let consists = |records: &[Value]| -> usize {
        of_kind(records, "edge")
            .into_iter()
            .filter(|edge| edge["arrow"] == "consists")
            .count()
    };
    let all = q.ok(&["export", "--workspace", "demo"]);
    let acme = q.ok(&["export", "--scope", "acme"]);
    let beta = q.ok(&["export", "--scope", "beta"]);
    // One group of three. It was made of the first scope's two, so that
    // scope's export gives the group and those two. The member that joined
    // from the other scope is in the workspace's export alone.
    assert_eq!((of_kind(&all, "bead").len(), consists(&all)), (1, 3));
    assert_eq!((of_kind(&acme, "bead").len(), consists(&acme)), (1, 2));
    assert_eq!((of_kind(&beta, "bead").len(), consists(&beta)), (0, 0));
    let group = of_kind(&all, "bead")[0]["record_key"]
        .as_str()
        .unwrap()
        .to_string();

    let mut whole = Follower::default();
    whole.take(&all);
    let mut scoped = Follower::of_one_scope();
    scoped.take(&acme);
    // One that follows the scope by the rule for a whole workspace.
    let mut by_the_whole_rule = Follower::default();
    by_the_whole_rule.take(&acme);
    let event_of = |words: &str| -> String {
        of_kind(&all, "chunk")
            .into_iter()
            .find(|chunk| chunk["text"].as_str().unwrap().contains(words))
            .unwrap()["event_id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    // Erases an event and hands each follower what its export then adds.
    let erase = |whole: &mut Follower, scoped: &mut Follower, words: &str| {
        q.ok(&[
            "erase",
            "--reason",
            "user_request",
            "event",
            &event_of(words),
        ]);
        let after = whole.acknowledged.to_string();
        whole.take(&q.ok(&["export", "--workspace", "demo", "--after", &after]));
        let after = scoped.acknowledged.to_string();
        scoped.take(&q.ok(&["export", "--scope", "acme", "--after", &after]));
    };
    // What a follower of the first scope would hold if it started now.
    let afresh = || -> Follower {
        let mut follower = Follower::of_one_scope();
        follower.take(&q.ok(&["export", "--scope", "acme"]));
        follower
    };
    let live_groups = || {
        count(
            &q,
            "SELECT count(*) FROM core_memory.beads WHERE kind = 'group' AND state = 'live'",
        )
    };

    // Both of the first scope's members are erased. The group lives on in
    // the member of the other scope, and every export still gives it.
    erase(&mut whole, &mut scoped, "Change of plan:");
    erase(&mut whole, &mut scoped, "write freeze");
    assert_eq!(live_groups(), 1);
    assert!(whole.held.contains_key(&group));
    assert_eq!(whole.held, rebuilt(&q).held);
    // The follower of the first scope was shown two members and both are
    // gone. It keeps the group, as an export of its scope made now does.
    assert!(scoped.held.contains_key(&group));
    assert_eq!(scoped.held, afresh().held);
    // By the rule for a whole workspace it would have dropped a group the
    // engine still holds, and differed from that export by it.
    let after = by_the_whole_rule.acknowledged.to_string();
    by_the_whole_rule.take(&q.ok(&["export", "--scope", "acme", "--after", &after]));
    assert!(!by_the_whole_rule.held.contains_key(&group));
    assert_ne!(by_the_whole_rule.held, afresh().held);

    // The last member is erased, and the group with it. The follower of
    // the workspace is shown that member go and drops the group.
    erase(&mut whole, &mut scoped, "Ready for the big bang cutover");
    assert_eq!(live_groups(), 0);
    assert!(!whole.held.contains_key(&group));
    assert_eq!(whole.held, rebuilt(&q).held);
    // The follower of the first scope is told nothing: the erasure is the
    // other scope's. It still holds the group's record, which an export of
    // its scope made now no longer gives. That record is all the two
    // differ by, and it holds IDs and nothing of any text.
    let fresh = afresh();
    assert!(!fresh.held.contains_key(&group));
    let stale: Vec<&String> = scoped
        .held
        .keys()
        .filter(|key| !fresh.held.contains_key(*key))
        .collect();
    assert_eq!(stale, [&group]);
    assert!(
        fresh
            .held
            .iter()
            .all(|(key, record)| scoped.held.get(key) == Some(record))
    );
    let record = &scoped.held[&group];
    assert_eq!(record["bead_kind"], "group");
    assert!(record.get("text").is_none(), "{record}");

    // No model was asked for any of it.
    assert_eq!(model.requests().len(), calls);
}
