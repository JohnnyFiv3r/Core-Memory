//! Runs `core-memory capture claude-code` on transcripts written here, in
//! the shape Claude Code writes them.

#![allow(clippy::unwrap_used)]

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};

const SESSION: &str = "5b1f8a52-7a4e-4c53-9d0b-2f5a4c1e8d10";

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
        "version": "2.1.346",
    })
}

fn typed(uuid: &str, text: &str) -> Value {
    let mut row = record("user", uuid, json!({"role": "user", "content": text}));
    row["origin"] = json!({"kind": "human"});
    row
}

fn said(uuid: &str, text: &str) -> Value {
    record(
        "assistant",
        uuid,
        json!({"role": "assistant", "model": "a-model", "content": [
            {"type": "thinking", "thinking": "not kept"},
            {"type": "text", "text": text},
        ]}),
    )
}

fn tool_result(uuid: &str) -> Value {
    record(
        "user",
        uuid,
        json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "t", "content": "what the tool printed"},
        ]}),
    )
}

fn tool_call(uuid: &str) -> Value {
    record(
        "assistant",
        uuid,
        json!({"role": "assistant", "model": "a-model", "content": [
            {"type": "tool_use", "id": "t", "name": "Bash", "input": {"command": "ls"}},
        ]}),
    )
}

fn bytes_of(rows: &[Value]) -> Vec<u8> {
    let mut out = Vec::new();
    for row in rows {
        out.extend_from_slice(row.to_string().as_bytes());
        out.push(b'\n');
    }
    out
}

fn write(path: &Path, rows: &[Value]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes_of(rows)).unwrap();
}

fn append(path: &Path, bytes: &[u8]) {
    std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

fn run_in(dir: &Path, database: Option<&str>, args: &[&str], stdin: Option<&str>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_core-memory"));
    command
        .args(args)
        .current_dir(dir)
        .env_remove("CORE_MEMORY_CONFIG")
        .env_remove("CORE_MEMORY_DATABASE_URL")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(url) = database {
        command.env("CORE_MEMORY_DATABASE_URL", url);
    }
    finish(command, stdin.unwrap_or_default().as_bytes())
}

/// Runs a command with `input` on its standard input. One that ends
/// without reading it, as a command that is missing does, has closed the
/// pipe by then or has not: neither is a failure of the test.
fn finish(mut command: Command, input: &[u8]) -> Output {
    let mut child = command.spawn().unwrap();
    match child.stdin.take().unwrap().write_all(input) {
        Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => panic!("standard input: {e}"),
        _ => {}
    }
    child.wait_with_output().unwrap()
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

/// A dry run needs no config file and no database.
#[test]
fn a_dry_run_counts_what_would_be_offered_and_opens_no_database() {
    let dir = tempfile::tempdir().unwrap();
    let transcript = dir.path().join("s1.jsonl");
    let rows = [
        json!({"type": "mode", "mode": "default"}),
        typed("u-1", "Why does the export time out?"),
        tool_call("a-1"),
        tool_result("u-2"),
        said("a-2", "The page size is unbounded."),
        typed("u-3", "Cap it at 500."),
    ];
    write(&transcript, &rows);
    append(&transcript, b"{\"type\":\"assistant\",\"unfinished");

    let output = run_in(
        dir.path(),
        None,
        &[
            "capture",
            "claude-code",
            "--scope",
            "work",
            "--dry-run",
            "s1.jsonl",
        ],
        None,
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let read = lines(&output);
    assert_eq!(read.len(), 1);
    assert_eq!(read[0]["dry_run"], true);
    assert_eq!(read[0]["statements"], json!({"user": 2, "assistant": 1}));
    assert_eq!(
        read[0]["left_out"],
        json!({"other_record": 1, "no_text": 1, "tool_result": 1})
    );
    assert_eq!(read[0]["would_be_refused"], json!({}));
    // The unfinished line was not read.
    let finished = bytes_of(&rows).len() as u64;
    assert_eq!(read[0]["read_to"], finished);
    assert!(read[0]["file_bytes"].as_u64().unwrap() > finished);
    // Nothing a transcript says is in what the command prints.
    let printed = String::from_utf8_lossy(&output.stdout).into_owned() + &stderr(&output);
    assert!(!printed.contains("export time out") && !printed.contains("unbounded"));
}

#[test]
fn a_file_that_cannot_be_read_does_not_stop_the_ones_after_it() {
    let dir = tempfile::tempdir().unwrap();
    write(&dir.path().join("s1.jsonl"), &[typed("u-1", "hello")]);
    let output = run_in(
        dir.path(),
        None,
        &[
            "capture",
            "claude-code",
            "--scope",
            "work",
            "--dry-run",
            "missing.jsonl",
            "s1.jsonl",
        ],
        None,
    );
    assert_eq!(output.status.code(), Some(1));
    let read = lines(&output);
    assert_eq!(read.len(), 2);
    assert!(
        read[0]["problem"]
            .as_str()
            .unwrap()
            .starts_with("cannot be opened")
    );
    assert_eq!(read[1]["statements"], json!({"user": 1}));
}

/// A hook that exits 2 stops Claude Code from ending its turn, so the hook
/// form never does.
#[test]
fn the_hook_form_fails_with_1_and_prints_nothing_on_standard_output() {
    let dir = tempfile::tempdir().unwrap();
    let hook = ["capture", "claude-code", "--scope", "work", "--hook"];
    for input in [
        "",
        "not json",
        "{}",
        r#"{"transcript_path": ""}"#,
        r#"{"transcript_path": 7}"#,
    ] {
        let output = run_in(dir.path(), None, &hook, Some(input));
        assert_eq!(output.status.code(), Some(1), "{input}");
        assert!(output.stdout.is_empty(), "{input}");
        assert!(stderr(&output).contains("transcript_path"), "{input}");
    }
    // A session that has said nothing yet has no file: nothing to do, and
    // no config or database is looked for.
    let output = run_in(
        dir.path(),
        None,
        &hook,
        Some(r#"{"hook_event_name": "SessionEnd", "transcript_path": "/nowhere/s.jsonl"}"#),
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
    // A turn that ended has one. Silence would pass for having stored it.
    let output = run_in(
        dir.path(),
        None,
        &hook,
        Some(r#"{"hook_event_name": "Stop", "transcript_path": "/nowhere/s.jsonl"}"#),
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(
        stderr(&output).contains("nothing was captured"),
        "{}",
        stderr(&output)
    );
}

/// Rows a capture would refuse whatever its database holds: one larger
/// than the profile takes, and one that holds a character PostgreSQL text
/// cannot.
fn refused_anywhere() -> [Value; 4] {
    [
        typed("u-1", "kept"),
        said("a-1", &"x".repeat((1 << 20) + 1)),
        typed("u-2", "cut\u{0}short"),
        said("a-2", "kept too"),
    ]
}

/// A dry run is how a capture is checked before it is relied on. What it
/// says would be stored is what would be.
#[test]
fn a_dry_run_counts_what_a_capture_would_refuse() {
    let dir = tempfile::tempdir().unwrap();
    write(&dir.path().join("s1.jsonl"), &refused_anywhere());
    let output = run_in(
        dir.path(),
        None,
        &[
            "capture",
            "claude-code",
            "--scope",
            "work",
            "--dry-run",
            "s1.jsonl",
        ],
        None,
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let read = lines(&output);
    assert_eq!(read[0]["statements"], json!({"user": 1, "assistant": 1}));
    assert_eq!(
        read[0]["would_be_refused"],
        json!({"oversize": 1, "malformed": 1})
    );
}

/// Claude Code's own examples write the path from the home directory.
#[test]
#[cfg(unix)]
fn a_hooks_path_from_the_home_directory_is_found() {
    let home = tempfile::tempdir().unwrap();
    write(
        &home.path().join("sessions/s1.jsonl"),
        &[typed("u-1", "hello")],
    );
    let mut command = Command::new(env!("CARGO_BIN_EXE_core-memory"));
    command
        .args(["capture", "claude-code", "--scope", "work", "--hook"])
        .current_dir(home.path())
        .env("HOME", home.path())
        .env_remove("CORE_MEMORY_CONFIG")
        .env_remove("CORE_MEMORY_DATABASE_URL")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = finish(
        command,
        br#"{"hook_event_name": "Stop", "transcript_path": "~/sessions/s1.jsonl"}"#,
    );
    // The file was found: the command went on to look for its config.
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("core-memory.toml"),
        "{}",
        stderr(&output)
    );
}

#[cfg(feature = "postgres-tests")]
mod with_a_store {
    use std::path::PathBuf;

    use core_memory_store_postgres::testing::TestDb;

    use super::*;

    /// An empty config, a migrated database, and scope `work` enrolled.
    struct Install {
        dir: tempfile::TempDir,
        db: TestDb,
    }

    impl Install {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("core-memory.toml"), "").unwrap();
            let install = Self {
                dir,
                db: TestDb::create_empty(),
            };
            install.ok(&["migrate"]);
            install.ok(&["scope", "add", "work", "--workspace", "me"]);
            install
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        fn run(&self, args: &[&str]) -> Output {
            run_in(self.dir.path(), Some(&self.db.url), args, None)
        }

        fn ok(&self, args: &[&str]) -> Vec<Value> {
            let output = self.run(args);
            assert!(output.status.success(), "{args:?}: {}", stderr(&output));
            lines(&output)
        }

        fn capture(&self, transcript: &str) -> Value {
            let mut read = self.ok(&["capture", "claude-code", "--scope", "work", transcript]);
            assert_eq!(read.len(), 1);
            read.remove(0)
        }

        fn hook(&self, scope: &str, transcript: &Path) -> Output {
            let input = json!({
                "session_id": SESSION,
                "transcript_path": transcript,
                "cwd": "/work/api",
                "hook_event_name": "Stop",
            });
            run_in(
                self.dir.path(),
                Some(&self.db.url),
                &["capture", "claude-code", "--scope", scope, "--hook"],
                Some(&input.to_string()),
            )
        }

        /// The stored events, in the order they were committed.
        fn events(&self) -> Vec<Value> {
            self.ok(&["export"])
                .into_iter()
                .filter(|r| r["record_kind"] == "event")
                .collect()
        }

        /// Each stored event's ID in its source and its text.
        fn stored(&self) -> Vec<(String, String)> {
            let records = self.ok(&["export"]);
            records
                .iter()
                .filter(|r| r["record_kind"] == "event")
                .map(|event| {
                    let text: String = records
                        .iter()
                        .filter(|r| {
                            r["record_kind"] == "chunk" && r["event_id"] == event["event_id"]
                        })
                        .map(|chunk| chunk["text"].as_str().unwrap())
                        .collect();
                    (
                        event["key"]["external_id"].as_str().unwrap().to_owned(),
                        text,
                    )
                })
                .collect()
        }
    }

    fn pair(id: &str, text: &str) -> (String, String) {
        (id.to_owned(), text.to_owned())
    }

    #[test]
    fn a_transcript_is_stored_once_and_read_on_from_where_it_ended() {
        let install = Install::new();
        let transcript = install.path("s1.jsonl");
        let first = [
            json!({"type": "mode", "mode": "default"}),
            typed("u-1", "Why does the export time out?"),
            tool_call("a-1"),
            tool_result("u-2"),
            said("a-2", "The page size is unbounded."),
            tool_call("a-3"),
        ];
        write(&transcript, &first);
        let to_a2 = bytes_of(&first[..5]).len() as u64;

        let read = install.capture("s1.jsonl");
        assert_eq!(read["from"], 0);
        // The position rests where the last stored statement's line ends,
        // not on the tool call after it.
        assert_eq!(read["to"], to_a2);
        assert_eq!(read["statements"], json!({"accepted": 2}));
        assert_eq!(
            read["left_out"],
            json!({"other_record": 1, "no_text": 2, "tool_result": 1})
        );
        assert_eq!(read["stopped"], Value::Null);
        assert_eq!(
            install.stored(),
            vec![
                pair("u-1", "Why does the export time out?"),
                pair("a-2", "The page size is unbounded."),
            ]
        );
        let events = install.events();
        for event in &events {
            assert_eq!(event["scope"], "work");
            assert_eq!(event["key"]["source_ns"], "claude-code/sessions");
            assert_eq!(event["source_profile"]["id"], "core.chat_transcript");
            assert_eq!(event["structure"]["session"], SESSION);
            assert_eq!(event["attributes"], json!({"cwd": "/work/api"}));
            assert_eq!(event["time_basis"], "source");
            assert_eq!(event["parser_contract_version"], "claude-code-transcript/1");
        }
        assert_eq!(
            events[0]["actor"],
            json!({"id": "user", "kind": "human", "role": "user"})
        );
        assert_eq!(
            events[1]["actor"],
            json!({"id": "claude-code", "kind": "agent", "role": "assistant"})
        );

        // Nothing new: nothing stored, and the position stays.
        let again = install.capture("s1.jsonl");
        assert_eq!(again["from"], to_a2);
        assert_eq!(again["to"], to_a2);
        assert_eq!(again["statements"], json!({}));
        assert_eq!(again["left_out"], json!({"no_text": 1}));
        assert_eq!(install.events().len(), 2);

        // The session goes on. Its last line is still being written.
        let more = [
            typed("u-3", "Cap it at 500."),
            said("a-4", "Capped at 500."),
        ];
        append(&transcript, &bytes_of(&more));
        let last = said("a-5", "The export now takes four seconds.").to_string();
        append(&transcript, &last.as_bytes()[..last.len() / 2]);
        let read = install.capture("s1.jsonl");
        assert_eq!(read["from"], to_a2);
        let to_a4 = (bytes_of(&first).len() + bytes_of(&more).len()) as u64;
        assert_eq!(read["to"], to_a4);
        assert_eq!(read["statements"], json!({"accepted": 2}));

        // The line is finished, by the hook this time.
        append(&transcript, &last.as_bytes()[last.len() / 2..]);
        append(&transcript, b"\n");
        let output = install.hook("work", &transcript);
        assert!(output.status.success(), "{}", stderr(&output));
        assert!(output.stdout.is_empty());
        assert_eq!(
            install.stored(),
            vec![
                pair("u-1", "Why does the export time out?"),
                pair("a-2", "The page size is unbounded."),
                pair("u-3", "Cap it at 500."),
                pair("a-4", "Capped at 500."),
                pair("a-5", "The export now takes four seconds."),
            ]
        );
        let done = install.capture("s1.jsonl");
        assert_eq!(done["from"], to_a4 + last.len() as u64 + 1);
        assert_eq!(done["statements"], json!({}));
    }

    /// A hook runs in the directory of the project it is working in, not
    /// the config's.
    #[test]
    fn the_config_is_found_by_its_environment_variable_from_any_directory() {
        let install = Install::new();
        let elsewhere = tempfile::tempdir().unwrap();
        let transcript = elsewhere.path().join("s1.jsonl");
        write(&transcript, &[typed("u-1", "one")]);
        let run = |config: Option<&Path>| {
            let mut command = Command::new(env!("CARGO_BIN_EXE_core-memory"));
            command
                .args(["capture", "claude-code", "--scope", "work", "s1.jsonl"])
                .current_dir(elsewhere.path())
                .env_remove("CORE_MEMORY_CONFIG")
                .env("CORE_MEMORY_DATABASE_URL", &install.db.url);
            if let Some(config) = config {
                command.env("CORE_MEMORY_CONFIG", config);
            }
            command.output().unwrap()
        };
        let output = run(None);
        assert_eq!(output.status.code(), Some(1));
        assert!(
            stderr(&output).contains("core-memory.toml"),
            "{}",
            stderr(&output)
        );
        let output = run(Some(&install.path("core-memory.toml")));
        assert!(output.status.success(), "{}", stderr(&output));
        assert_eq!(lines(&output)[0]["statements"], json!({"accepted": 1}));
    }

    #[test]
    fn statements_stored_already_are_replays_wherever_they_are_found() {
        let install = Install::new();
        let rows = [
            typed("u-1", "one"),
            said("a-1", "two"),
            typed("u-2", "three"),
        ];
        write(&install.path("s1.jsonl"), &rows);
        assert_eq!(
            install.capture("s1.jsonl")["statements"],
            json!({"accepted": 3})
        );

        // The same records under another file's name, with more after them.
        let mut longer = rows.to_vec();
        longer.push(said("a-2", "four"));
        write(&install.path("copy/s2.jsonl"), &longer);
        let read = install.capture("copy/s2.jsonl");
        assert_eq!(read["from"], 0);
        assert_eq!(read["to"], bytes_of(&longer).len());
        assert_eq!(read["statements"], json!({"replay": 3, "accepted": 1}));
        assert_eq!(install.events().len(), 4);

        // A file is known by its own name, wherever it is moved to.
        std::fs::rename(install.path("copy/s2.jsonl"), install.path("s2.jsonl")).unwrap();
        let moved = install.capture("s2.jsonl");
        assert_eq!(moved["from"], bytes_of(&longer).len());
        assert_eq!(moved["statements"], json!({}));
    }

    #[test]
    fn a_file_the_stored_position_was_not_taken_from_is_not_read() {
        let install = Install::new();
        let transcript = install.path("s1.jsonl");
        let rows = [typed("u-1", "one"), said("a-1", "two")];
        write(&transcript, &rows);
        install.capture("s1.jsonl");
        let stored = install.stored();

        let refused = |what: &str| {
            let output = install.run(&["capture", "claude-code", "--scope", "work", "s1.jsonl"]);
            assert_eq!(output.status.code(), Some(1), "{what}");
            let read = lines(&output);
            let problem = read[0]["problem"].as_str().unwrap();
            assert!(
                problem.contains("is not the file the position"),
                "{what}: {problem}"
            );
            assert_eq!(install.stored(), stored, "{what}");
            // The hook says so too, and not by a status that would hold
            // the session's turn open.
            let output = install.hook("work", &transcript);
            assert_eq!(output.status.code(), Some(1), "{what}");
            assert!(output.stdout.is_empty(), "{what}");
            assert!(
                stderr(&output).contains("is not the file the position"),
                "{what}"
            );
        };

        // Another session's records under the same name, as long or longer.
        write(
            &transcript,
            &[
                typed("u-8", "eight"),
                said("a-9", "nine"),
                typed("u-10", "ten"),
            ],
        );
        refused("another file");
        // Cut short.
        write(&transcript, &rows[..1]);
        refused("a shorter file");
        // Put back, it is read on as before.
        write(&transcript, &rows);
        append(&transcript, &bytes_of(&[typed("u-2", "three")]));
        assert_eq!(
            install.capture("s1.jsonl")["statements"],
            json!({"accepted": 1})
        );
    }

    #[test]
    fn a_statement_that_cannot_be_stored_is_passed_over() {
        let install = Install::new();
        let rows = [typed("u-1", "to be erased"), said("a-1", "kept")];
        write(&install.path("s1.jsonl"), &rows);
        install.capture("s1.jsonl");
        let erased = install.events()[0]["event_id"].as_str().unwrap().to_owned();
        install.ok(&["erase", "--reason", "user_request", "event", &erased]);

        // Offered again from another file: the erased statement stays
        // erased, a record with the same ID and other words is not taken
        // for it, and the position moves past both with what is stored.
        let again = [
            typed("u-1", "to be erased"),
            said("a-1", "kept, but worded another way"),
            typed("u-2", "new"),
            said("a-2", &"x".repeat((1 << 20) + 1)),
        ];
        write(&install.path("s2.jsonl"), &again);
        let read = install.capture("s2.jsonl");
        assert_eq!(
            read["statements"],
            json!({"tombstoned": 1, "identity_conflict": 1, "accepted": 1, "oversize": 1})
        );
        assert_eq!(read["to"], bytes_of(&again[..3]).len());
        assert_eq!(
            install.stored(),
            vec![pair("a-1", "kept"), pair("u-2", "new")]
        );
    }

    /// What a dry run says a capture would refuse is what one refuses.
    #[test]
    fn a_dry_run_and_a_capture_refuse_the_same_statements() {
        let install = Install::new();
        let rows = refused_anywhere();
        write(&install.path("s1.jsonl"), &rows);
        let tried = lines(&install.run(&[
            "capture",
            "claude-code",
            "--scope",
            "work",
            "--dry-run",
            "s1.jsonl",
        ]));
        let read = install.capture("s1.jsonl");
        assert_eq!(
            read["statements"],
            json!({"accepted": 2, "oversize": 1, "malformed": 1})
        );
        assert_eq!(
            tried[0]["would_be_refused"],
            json!({"oversize": 1, "malformed": 1})
        );
        assert_eq!(tried[0]["statements"], json!({"user": 1, "assistant": 1}));
        assert_eq!(
            install.stored(),
            vec![pair("u-1", "kept"), pair("a-2", "kept too")]
        );
    }

    #[test]
    fn nothing_is_captured_for_a_scope_that_is_not_active() {
        let install = Install::new();
        let transcript = install.path("s1.jsonl");
        write(&transcript, &[typed("u-1", "one")]);

        let output = install.hook("elsewhere", &transcript);
        assert_eq!(output.status.code(), Some(1));
        assert!(
            stderr(&output).contains("scope add elsewhere"),
            "{}",
            stderr(&output)
        );

        install.ok(&["scope", "pause", "work"]);
        let output = install.run(&["capture", "claude-code", "--scope", "work", "s1.jsonl"]);
        assert_eq!(output.status.code(), Some(1));
        assert!(
            stderr(&output).contains("paused or revoked"),
            "{}",
            stderr(&output)
        );
        assert!(install.events().is_empty());

        install.ok(&["scope", "resume", "work"]);
        assert_eq!(
            install.capture("s1.jsonl")["statements"],
            json!({"accepted": 1})
        );
    }

    /// The plugin's hook lines, run the way Claude Code runs them: by a
    /// shell, in the project's directory, with the hook's JSON on standard
    /// input.
    #[test]
    #[cfg(unix)]
    fn the_plugins_hooks_store_a_session_and_never_hold_a_turn_open() {
        let install = Install::new();
        let hooks: Value = serde_json::from_str(
            &std::fs::read_to_string(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../plugins/claude-code/hooks/hooks.json"),
            )
            .unwrap(),
        )
        .unwrap();
        let events: Vec<&String> = hooks["hooks"].as_object().unwrap().keys().collect();
        assert_eq!(events, ["SessionEnd", "Stop"]);
        let line = |event: &str| {
            let entries = hooks["hooks"][event].as_array().unwrap();
            assert_eq!(entries.len(), 1, "{event}");
            let hook = &entries[0]["hooks"][0];
            assert_eq!(hook["type"], "command");
            hook["command"].as_str().unwrap().to_owned()
        };

        let project = tempfile::tempdir().unwrap();
        let transcript = project.path().join("s1.jsonl");
        let built = Path::new(env!("CARGO_BIN_EXE_core-memory"))
            .parent()
            .unwrap();
        let config = install.path("core-memory.toml");
        let run = |event: &str, path: &Path, scope: Option<&str>| {
            let input = json!({
                "session_id": SESSION,
                "transcript_path": transcript,
                "cwd": project.path(),
                "hook_event_name": event,
            });
            let mut command = Command::new("/bin/sh");
            command
                .args(["-c", &line(event)])
                .current_dir(project.path())
                .env("PATH", path)
                .env("CORE_MEMORY_CONFIG", &config)
                .env("CORE_MEMORY_DATABASE_URL", &install.db.url)
                .env_remove("CORE_MEMORY_SCOPE")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            if let Some(scope) = scope {
                command.env("CORE_MEMORY_SCOPE", scope);
            }
            finish(command, input.to_string().as_bytes())
        };

        write(&transcript, &[typed("u-1", "one"), said("a-1", "two")]);
        let output = run("Stop", built, Some("work"));
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert!(output.stdout.is_empty());
        assert_eq!(
            install.stored(),
            vec![pair("u-1", "one"), pair("a-1", "two")]
        );

        append(&transcript, &bytes_of(&[typed("u-2", "three")]));
        let output = run("SessionEnd", built, Some("work"));
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert_eq!(install.stored().len(), 3);

        // Without a scope named, the plugin's own: not enrolled here.
        let output = run("Stop", built, None);
        assert_eq!(output.status.code(), Some(1));
        assert!(
            stderr(&output).contains("scope add claude-code"),
            "{}",
            stderr(&output)
        );

        // Exit status 2 from a Stop hook makes Claude Code carry the turn
        // on. No failure of the command comes out as that: not a command
        // that is missing, nor one too old to know `capture`, which fails
        // as wrong usage does.
        let nowhere = tempfile::tempdir().unwrap();
        for event in ["Stop", "SessionEnd"] {
            let output = run(event, nowhere.path(), Some("work"));
            assert_eq!(output.status.code(), Some(1), "{event}");
        }
        let old = nowhere.path().join("core-memory");
        std::fs::write(&old, "#!/bin/sh\nexit 2\n").unwrap();
        std::fs::set_permissions(&old, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        for event in ["Stop", "SessionEnd"] {
            let output = run(event, nowhere.path(), Some("work"));
            assert_eq!(output.status.code(), Some(1), "{event}");
        }
        assert_eq!(install.stored().len(), 3);
    }

    /// Two hooks of one session can fire together. Whichever way their
    /// admissions fall, each statement is stored once and neither fails.
    #[test]
    fn two_readings_of_one_file_at_once_store_each_statement_once() {
        let install = Install::new();
        let transcript = install.path("s1.jsonl");
        let rows: Vec<Value> = (0..60)
            .map(|i| {
                if i % 2 == 0 {
                    typed(&format!("u-{i}"), &format!("question {i}"))
                } else {
                    said(&format!("a-{i}"), &format!("answer {i}"))
                }
            })
            .collect();
        write(&transcript, &rows);

        let outputs: Vec<Output> = std::thread::scope(|scope| {
            let readers: Vec<_> = (0..3)
                .map(|_| scope.spawn(|| install.hook("work", &transcript)))
                .collect();
            readers.into_iter().map(|r| r.join().unwrap()).collect()
        });
        for output in &outputs {
            assert!(output.status.success(), "{}", stderr(output));
        }
        let stored = install.stored();
        assert_eq!(stored.len(), 60);
        let ids: std::collections::BTreeSet<&str> =
            stored.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids.len(), 60);

        // Whoever stopped early left nothing behind: one more reading
        // finds the position at the end, or moves it there with replays.
        install.capture("s1.jsonl");
        let done = install.capture("s1.jsonl");
        assert_eq!(done["from"], bytes_of(&rows).len());
        assert_eq!(done["statements"], json!({}));
        assert_eq!(install.events().len(), 60);
    }
}
