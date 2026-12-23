//! Holds the recall skill of the Claude Code plugin to what the
//! `core-memory` command does: its commands run as they are written, and
//! what it quotes is what the command prints. That Claude follows the
//! skill is not tested here.

#![allow(clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use core_memory_contract::{RecallAnswer, SelectAnswer};
use core_memory_core::AnswerForm;
use serde_json::json;

fn skill() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../plugins/claude-code/skills/recall/SKILL.md");
    std::fs::read_to_string(path).unwrap()
}

/// The section on an answer with nothing in it and on a command that fails.
fn when_nothing_comes_back() -> String {
    let skill = skill();
    let (_, rest) = skill
        .split_once("\n## When no statement comes back\n")
        .unwrap();
    rest.split("\n## ").next().unwrap().to_owned()
}

/// What the skill sets in backticks in that section.
fn quoted() -> Vec<String> {
    let section = when_nothing_comes_back();
    section
        .split('`')
        .skip(1)
        .step_by(2)
        .map(str::to_owned)
        .collect()
}

/// A folder with the empty config that is enough to recall by words.
struct Setup {
    dir: tempfile::TempDir,
}

impl Setup {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("core-memory.toml"), "").unwrap();
        Self { dir }
    }

    fn config(&self) -> PathBuf {
        self.dir.path().join("core-memory.toml")
    }

    /// `program` with the three names the plugin's guide sets, and no other
    /// of the engine's.
    fn command(&self, program: &str, database: Option<&str>) -> Command {
        let mut command = Command::new(program);
        command
            .current_dir(self.dir.path())
            .env_remove("CORE_MEMORY_SCOPE")
            .env_remove("CORE_MEMORY_DATABASE_URL")
            .env("CORE_MEMORY_CONFIG", self.config());
        if let Some(url) = database {
            command.env("CORE_MEMORY_DATABASE_URL", url);
        }
        command
    }

    fn run(&self, database: Option<&str>, args: &[&str]) -> Output {
        self.command(env!("CARGO_BIN_EXE_core-memory"), database)
            .args(args)
            .output()
            .unwrap()
    }
}

/// The command failed as the skill says one does: no answer, and the reason
/// in a line of its own that holds what the skill quotes.
fn assert_not_read(output: &Output, status: i32, reason: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(status), "{stderr}");
    assert!(output.stdout.is_empty(), "it printed an answer");
    assert!(
        stderr
            .lines()
            .any(|line| line.starts_with("core-memory:") && line.contains(reason)),
        "{stderr}"
    );
    assert!(quoted().iter().any(|q| q == reason), "{reason}");
}

const RECALL: [&str; 6] = ["recall", "--text", "--scope", "claude-code", "--", "export"];

/// A client loads the description alone and chooses by it. The skill format
/// allows 1,024 characters.
#[test]
fn the_description_says_when_to_use_it_and_when_not_to() {
    let skill = skill();
    let (header, _) = skill
        .strip_prefix("---\n")
        .unwrap()
        .split_once("\n---\n")
        .unwrap();
    let fields: Vec<(&str, &str)> = header
        .lines()
        .map(|line| line.split_once(": ").unwrap())
        .collect();
    let [("name", "recall"), ("description", description)] = fields[..] else {
        panic!("{header}");
    };
    assert!(description.chars().count() <= 1024);
    // An unquoted YAML value cannot hold either.
    assert!(!description.contains(": ") && !description.contains(" #"));
    for said in [
        "earlier Claude Code sessions",
        "Use when ",
        "Not for ",
        "another connected memory",
        "asks to leave memory out",
    ] {
        assert!(description.contains(said), "{said}");
    }
}

#[test]
fn every_option_the_skill_names_is_one_the_command_has() {
    let setup = Setup::new();
    let help: String = ["recall", "select"]
        .iter()
        .map(|command| {
            let output = setup.run(None, &[command, "--help"]);
            assert!(output.status.success());
            String::from_utf8(output.stdout).unwrap()
        })
        .collect();
    let skill = skill();
    let mut named: Vec<&str> = skill
        .split(|c: char| !(c.is_ascii_lowercase() || c == '-'))
        .filter(|word| word.starts_with("--") && word.len() > 3)
        .filter(|word| *word != "---")
        .collect();
    named.sort_unstable();
    named.dedup();
    assert!(named.contains(&"--text") && named.contains(&"--include-ended"));
    for option in named {
        assert!(help.contains(option), "{option}");
    }
}

#[test]
fn a_memory_that_is_not_set_up_or_cannot_be_reached_is_not_an_empty_one() {
    let setup = Setup::new();
    assert_not_read(&setup.run(None, &RECALL), 1, "must hold the PostgreSQL URL");

    // Nothing listens on a port that was free a moment ago.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let nobody = format!("postgresql://postgres@127.0.0.1:{port}/postgres");
    assert_not_read(
        &setup.run(Some(&nobody), &RECALL),
        75,
        "the store is unavailable",
    );
    assert!(when_nothing_comes_back().contains("with exit status 75"));

    std::fs::remove_file(setup.config()).unwrap();
    let mut command = setup.command(env!("CARGO_BIN_EXE_core-memory"), Some(&nobody));
    command.env_remove("CORE_MEMORY_CONFIG").args(RECALL);
    assert_not_read(
        &command.output().unwrap(),
        1,
        "core-memory.toml: No such file",
    );
}

/// The section as one line, so that a phrase is found wherever it wraps.
fn unwrapped() -> String {
    let section = when_nothing_comes_back();
    section.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// An answer with nothing in it may come from a search that was not made
/// or not finished. A line below the first says so, and the skill sends the
/// agent to that line before it says that nothing was found.
#[test]
fn an_answer_with_nothing_in_it_says_what_was_not_searched() {
    let recalled = |found: &str, words: &str, meaning: &str| {
        let answer: RecallAnswer = serde_json::from_value(json!({
            "found": found, "beads": [], "arrows": [], "linked_omitted": 0,
            "words": words, "meaning": meaning,
        }))
        .unwrap();
        AnswerForm::Text.write(&answer).unwrap()
    };
    let selected = |found: &str, words: &str, meaning: &str| {
        let answer: SelectAnswer = serde_json::from_value(json!({
            "columns": ["text"], "rows": [],
            "searches": [{"found": found, "hits": 0, "words": words, "meaning": meaning}],
        }))
        .unwrap();
        AnswerForm::Text.write_rows(&answer).unwrap()
    };
    let skill = unwrapped();
    let first = "Read the lines below the first before you say that nothing was found.";
    assert!(skill.contains(first));
    for (text, start, says, told) in [
        (
            recalled("no_match", "used", "unavailable"),
            "Nothing in memory matches the query",
            "The search by meaning could not be made in time",
            "could not be made",
        ),
        (
            recalled("not_searched", "unavailable", "not_configured"),
            "Nothing was searched",
            "The search by words ran out of time",
            "ran out of time",
        ),
        (
            selected("no_terms", "no_terms", "not_asked"),
            "No rows",
            "it has no word to look for",
            "`no word to look for`",
        ),
    ] {
        let (line, below) = text.split_once('\n').unwrap();
        assert!(line.starts_with(start), "{text}");
        assert!(below.contains(says), "{text}");
        assert!(skill.contains(told), "{told}");
    }
}

#[cfg(feature = "postgres-tests")]
mod with_a_store {
    use super::*;

    use core_memory_store_postgres::testing::TestDb;

    const CAPPED: &str = "Cap the page size of the nightly export at 500.";
    const ELSEWHERE: &str = "The nightly export of the other project has no page size.";

    /// A schema and one enrolled scope for each name, with nothing stored.
    fn enrolled(setup: &Setup, scopes: &[&str]) -> TestDb {
        let db = TestDb::create_empty();
        let ok = |args: &[&str]| {
            let output = setup.run(Some(&db.url), args);
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            assert!(output.status.success(), "{args:?}: {stderr}");
        };
        ok(&["migrate"]);
        for scope in scopes {
            ok(&["scope", "add", scope, "--workspace", scope]);
        }
        db
    }

    /// Stores what a user typed in a session, as the plugin's hook does.
    fn capture(setup: &Setup, db: &TestDb, scope: &str, text: &str) {
        let transcript = setup.dir.path().join(format!("{scope}.jsonl"));
        let row = json!({
            "parentUuid": null,
            "isSidechain": false,
            "type": "user",
            "message": {"role": "user", "content": text},
            "origin": {"kind": "human"},
            "uuid": format!("{scope}-1"),
            "timestamp": "2026-12-14T09:30:00.250Z",
            "sessionId": format!("session-{scope}"),
            "cwd": "/work/api",
            "version": "2.1.346",
        });
        std::fs::write(&transcript, format!("{row}\n")).unwrap();
        let file = transcript.to_str().unwrap();
        let args = ["capture", "claude-code", "--scope", scope, file];
        let output = setup.run(Some(&db.url), &args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
    }

    fn answer(output: &Output) -> String {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        String::from_utf8(output.stdout.clone()).unwrap()
    }

    #[test]
    fn its_commands_run_as_they_are_written_in_the_scope_that_is_set() {
        let setup = Setup::new();
        let db = enrolled(&setup, &["claude-code", "work"]);
        capture(&setup, &db, "claude-code", CAPPED);
        capture(&setup, &db, "work", ELSEWHERE);

        let skill = skill();
        let blocks: Vec<&str> = skill
            .split("```bash\n")
            .skip(1)
            .map(|rest| rest.split("```").next().unwrap())
            .collect();
        assert_eq!(blocks.len(), 2, "a recall and a select");

        let binary = Path::new(env!("CARGO_BIN_EXE_core-memory"));
        let path = std::env::join_paths(
            std::iter::once(binary.parent().unwrap().to_owned())
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        for block in blocks {
            for (scope, holds, not) in
                [(None, CAPPED, ELSEWHERE), (Some("work"), ELSEWHERE, CAPPED)]
            {
                let mut shell = setup.command("bash", Some(&db.url));
                shell.args(["-c", block]).env("PATH", &path);
                if let Some(scope) = scope {
                    shell.env("CORE_MEMORY_SCOPE", scope);
                }
                let text = answer(&shell.output().unwrap());
                assert!(text.contains(holds), "{block}\n{text}");
                assert!(!text.contains(not), "{block}\n{text}");
            }
        }
    }

    #[test]
    fn nothing_found_nothing_searched_and_not_read_are_told_apart() {
        let setup = Setup::new();
        let db = enrolled(&setup, &["claude-code"]);
        let recall = |words: &str| {
            let args = ["recall", "--text", "--scope", "claude-code", "--", words];
            answer(&setup.run(Some(&db.url), &args))
        };
        let select = |sql: &str| {
            let args = ["select", "--text", "--scope", "claude-code", sql];
            answer(&setup.run(Some(&db.url), &args))
        };
        let count = "SELECT count(*) FROM statements";
        let mut seen = vec![count];

        // An empty memory and one that holds other words answer alike.
        for stored in [0, 1] {
            if stored == 1 {
                capture(&setup, &db, "claude-code", CAPPED);
            }
            for (text, start) in [
                (recall("turbine"), "Nothing in memory matches the query"),
                (
                    select("SELECT text FROM statements WHERE text = 'turbine'"),
                    "No rows",
                ),
                (recall("the of and"), "Nothing was searched"),
            ] {
                assert!(text.starts_with(start), "{text}");
                seen.push(start);
            }
            assert!(select(count).ends_with(&format!("[{stored}]\n")));
        }

        let nowhere = ["recall", "--text", "--scope", "nowhere", "--", "export"];
        assert_not_read(&setup.run(Some(&db.url), &nowhere), 1, "is not enrolled");

        // What a search could not do is said below the first line.
        let common = select(
            "SELECT s.text FROM memory_search('the of and') AS m \
             JOIN statements AS s USING (statement_id)",
        );
        assert!(common.starts_with("No rows"), "{common}");
        assert!(common.contains("no word to look for"), "{common}");

        // Whatever else the section quotes has a test of its own above, or
        // names a command.
        seen.extend([
            "is not enrolled",
            "the store is unavailable",
            "must hold the PostgreSQL URL",
            "core-memory.toml: No such file",
            "no word to look for",
            "core-memory:",
            "core-memory",
            "select",
        ]);
        for quote in quoted() {
            assert!(seen.contains(&quote.as_str()), "{quote}");
        }
    }

    /// A mistake in the command fails as a memory that cannot be read does:
    /// the same status, and a line that starts the same way. The skill has
    /// the agent correct it, and the corrected command is answered.
    #[test]
    fn a_mistake_in_the_command_is_not_a_memory_that_could_not_be_read() {
        let setup = Setup::new();
        let db = enrolled(&setup, &["claude-code"]);
        capture(&setup, &db, "claude-code", CAPPED);
        let run = |args: &[&str]| setup.run(Some(&db.url), args);
        let select = |sql: &str| run(&["select", "--text", "--scope", "claude-code", sql]);

        for (output, fault) in [
            (select("SELECT txt FROM statements"), "does not exist"),
            (select("DELETE FROM statements"), "only a SELECT is run"),
            (
                run(&[
                    "recall",
                    "--text",
                    "--limit",
                    "500",
                    "--scope",
                    "claude-code",
                    "--",
                    "export",
                ]),
                "limit must be between",
            ),
        ] {
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(1), "{stderr}");
            assert!(output.stdout.is_empty(), "it printed an answer");
            assert!(
                stderr
                    .lines()
                    .any(|line| line.starts_with("core-memory:") && line.contains(fault)),
                "{stderr}"
            );
        }
        assert!(answer(&select("SELECT text FROM statements")).contains(CAPPED));

        let skill = unwrapped();
        let correct = skill.find("correct the command and run it again").unwrap();
        let tell = skill
            .find("For any other reason memory was not read.")
            .unwrap();
        assert!(correct < tell);
    }
}
