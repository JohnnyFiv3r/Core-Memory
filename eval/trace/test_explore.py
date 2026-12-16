"""Checks for explore.py, with a scripted judge in place of a model: no
PostgreSQL, model or network.

    python3 -I eval/trace/test_explore.py
"""

import importlib.util
import json
import subprocess
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
EXPLORE = HERE / "explore.py"
JOURNAL = HERE / "journal.toml"
TO_EVENTS = HERE / "journal_to_events.py"

spec = importlib.util.spec_from_file_location("explore", EXPLORE)
explore = importlib.util.module_from_spec(spec)
spec.loader.exec_module(explore)

# Twelve statements, and a judge's window taken as five. The plan is made in
# s1 and dropped in s12, in other words; s2 repeats s12's words and has
# nothing to do with it; s4 is asked for and s10 says it was done; s11 is
# the small talk just before s12.
TEXT = {
    "s1": "We will rent the hall on Elm Street for the spring concert.",
    "s2": "Nobody could afford the deposit that the landlord wanted last year.",
    "s4": "Someone should call the piano tuner before spring.",
    "s10": "The piano is tuned at last.",
    "s11": "Lovely weather today.",
    "s12": "Nobody could afford the deposit, so that is off.",
}
PLAN = [{"id": "plan", "earlier": "s1", "later": "s12"}]
PAIRS = PLAN + [
    {"id": "echo", "earlier": "s2", "later": "s12", "kind": "control"},
    {"id": "done", "earlier": "s4", "later": "s10"},
]
# What the scripted judge does for a new statement, by words of it. A turn
# is searches, each an arrow and a query; or an answer, each a statement and
# an arrow, the statement named by words of it as a search returned it.
FOUND = {
    "so that is off": [
        {"searches": [["withdraws", "rent hall concert"], ["cause-by", "landlord deposit"]]},
        {"answer": [["rent the hall", "withdraws"]]},
    ],
    "piano is tuned": [
        {"searches": [["implem", "call piano tuner"]]},
        {"answer": [["piano tuner", "implem"]]},
    ],
}

# A driver that plays a script. The model's name is the script's path, and
# what the judge was sent is written beside it.
DRIVER = '''
import json


class Driver:
    def __init__(self, model, effort):
        with open(model, encoding="utf-8") as f:
            self.script = json.load(f)
        self.log = open(model + ".log", "a", encoding="utf-8")
        self.note(effort=effort)

    def note(self, **what):
        self.log.write(json.dumps(what) + "\\n")
        self.log.flush()

    def begin(self, system, tool, user):
        new = user.split("The new statement", 1)[1]
        self.turns = list(next((turns for words, turns in self.script.items() if words in new), []))
        self.found, self.calls = [], 0
        self.note(system=system, tool=tool, user=user)

    def turn(self):
        step = self.turns.pop(0) if self.turns else {"answer": []}
        usage = {"input_tokens": 100, "cached_tokens": 40, "output_tokens": 10}
        if "searches" in step:
            asked = []
            for arrow, query in step["searches"]:
                self.calls += 1
                asked.append({"id": f"call-{self.calls}", "input": {"arrow": arrow, "earlier_statement": query}})
            return {"searches": asked, "text": "", **usage}
        if "text" in step:
            return {"searches": [], "text": step["text"], **usage}
        arrows = [{"to": next((i for text, i in self.found if to in text), to), "arrow": arrow}
                  for to, arrow in step["answer"]]
        return {"searches": [], "text": "Here it is: " + json.dumps({"arrows": arrows}), **usage}

    def results(self, results):
        for r in results:
            self.note(result=r["content"])
            try:
                self.found += [(hit["text"], hit["id"]) for hit in json.loads(r["content"])]
            except ValueError:
                pass

    def say(self, text):
        self.note(said=text)
'''


def export(scope="demo"):
    """Statements s1..s12 in time order, said by Ana."""
    records = []
    for n in range(1, 13):
        name = f"s{n}"
        records.append(
            {"record_kind": "event", "event_id": f"e-{name}", "seq": n, "time_at": f"2024-01-{n:02d}T09:00:00Z",
             "chunk_count": 1, "key": {"scope": scope, "external_id": name}, "actor": {"id": "Ana"}}
        )
        records.append(
            {"record_kind": "chunk", "chunk_id": f"c-{name}", "event_id": f"e-{name}", "ordinal": 0,
             "text": TEXT.get(name, f"Filler number {n} about gardening.")}
        )
    return records


def event(external, content, actor=None, source="notes"):
    """A SourceEvent as `core-memory ingest` takes one."""
    made = {"scope": "other", "source_ns": source, "external_id": external, "profile_id": "p",
            "media_type": "text/plain", "content": content, "parser_contract_version": "1"}
    if actor:
        made["actor"] = {"id": actor, "kind": "human"}
    return made


class Ran:
    """One run: what it printed, what the judge was sent, and what --out kept."""

    def __init__(self, done, log, kept):
        self.returncode, self.out, self.err = done.returncode, done.stdout, done.stderr
        self.log, self.kept = log, kept

    def sent(self, key):
        return [entry[key] for entry in self.log if key in entry]


def run(script=FOUND, pairs=PAIRS, records=None, extra=("--window", "5"), also=None, journal=None,
        driver=DRIVER, model=True, more=None):
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        records = export() if records is None else records
        (tmp / "export.jsonl").write_text("".join(json.dumps(r) + "\n" for r in records), encoding="utf-8")
        (tmp / "script.json").write_text(json.dumps(script), encoding="utf-8")
        (tmp / "driver.py").write_text(driver, encoding="utf-8")
        args = [sys.executable, "-I", str(EXPLORE), str(tmp / "export.jsonl"), "--driver", str(tmp / "driver.py"),
                "--out", str(tmp / "kept.jsonl"), *extra]
        if model:
            args += ["--model", str(tmp / "script.json")]
        if journal is not None:
            args += ["--journal", str(journal)]
        elif pairs is not None:
            (tmp / "pairs.json").write_text(json.dumps(pairs), encoding="utf-8")
            args += ["--pairs", str(tmp / "pairs.json")]
        if also is not None:
            (tmp / "extra.jsonl").write_text("".join(json.dumps(e) + "\n" for e in also), encoding="utf-8")
            args += ["--also", str(tmp / "extra.jsonl")]
        if more is not None:
            # A second file of the same name, in a directory of its own.
            (tmp / "more").mkdir()
            (tmp / "more" / "extra.jsonl").write_text("".join(json.dumps(e) + "\n" for e in more), encoding="utf-8")
            args.append(str(tmp / "more" / "extra.jsonl"))
        done = subprocess.run(args, capture_output=True, text=True, check=False)
        log = tmp / "script.json.log"
        kept = tmp / "kept.jsonl"
        return Ran(done,
                   [json.loads(line) for line in log.read_text(encoding="utf-8").splitlines()] if log.exists() else [],
                   [json.loads(line) for line in kept.read_text(encoding="utf-8").splitlines()] if kept.exists() else [])


def table(out, title):
    """The rows of the first table under `title`, as lists of cells."""
    rows = []
    for line in out.split(title, 1)[1].splitlines():
        if line.startswith("|---"):
            rows.clear()  # the row above it was the heading
        elif line.startswith("|"):
            rows.append([c.strip() for c in line.strip("|").split("|")])
        elif rows:
            break
    return rows


class Explore(unittest.TestCase):
    def test_a_long_statement_is_shown_by_its_start_unless_asked_whole(self):
        # The plan, and then far more than 400 characters, with a word at
        # the very end that only the whole statement holds.
        records = export()
        for record in records:
            if record.get("chunk_id") == "c-s1":
                record["text"] = TEXT["s1"] + " and so on" * 60 + " LASTWORD"
        hits = lambda ran: [hit for content in ran.sent("result") for hit in json.loads(content)]
        ran = run(records=records, pairs=PLAN)
        self.assertEqual(ran.returncode, 0, ran.err)
        plan = [hit["text"] for hit in hits(ran) if "rent the hall" in hit["text"]]
        self.assertTrue(plan and all(len(text) == 400 and "LASTWORD" not in text for text in plan), plan)
        self.assertIn("Statements searched that are longer than the 400 characters a judge is shown of one: 1.",
                      ran.out)
        whole = run(records=records, pairs=PLAN, extra=("--window", "5", "--shown", "0"))
        self.assertEqual(whole.returncode, 0, whole.err)
        plan = [hit["text"] for hit in hits(whole) if "rent the hall" in hit["text"]]
        self.assertTrue(plan and all(text.endswith("LASTWORD") for text in plan), plan)
        self.assertNotIn("Statements searched that are longer", whole.out)
        # Nothing is said of it where no statement is that long.
        self.assertNotIn("Statements searched that are longer", run().out)
        self.assertNotEqual(run(extra=("--shown", "-1")).returncode, 0)

    def test_the_judge_finds_by_its_own_searches_what_its_words_do_not(self):
        ran = run()
        self.assertEqual(ran.returncode, 0, ran.err)
        self.assertIn("2 statements explored, the later one of 3 pairs more than 5 apart.", ran.out)
        # One search by s12's own words finds the lookalike and not the
        # plan; the judge's finds the plan, and gives the lookalike no arrow.
        self.assertEqual(table(ran.out, "statements explored"), [
            ["one search by the statement's own words, in the first 2", "1", "1"],
            ["one search by the statement's own words, in the first 8", "1", "1"],
            ["one search by the statement's own words, in the first 48", "1", "1"],
            ["came up in a search the judge made", "2", "1"],
            ["was given an arrow by the judge", "2", "0"],
        ])
        self.assertEqual(table(ran.out, "### Each pair"), [
            ["plan", "history", "11", "not found", "yes", "withdraws"],
            ["echo", "control", "10", "1", "yes", "none"],
            ["done", "history", "6", "1", "yes", "implem"],
        ])
        self.assertIn("Arrows to the earlier statement of a history: implem 1, withdraws 1.", ran.out)
        self.assertIn("Arrows written in all: 2. To a statement of its own history: 2. To a control: 0. "
                      "To a statement of --also: 0. To a statement the pairs do not name with it: 0.", ran.out)
        self.assertIn("Searches made: cause-by 1, implem 1, withdraws 1.", ran.out)
        self.assertIn("Told to search before its answer was taken: 0 statements. Never searched: 0.", ran.out)
        self.assertIn("- s10 implem s4 (its history)\n- s12 withdraws s1 (its history)\n", ran.out)
        self.assertIn("4 calls, 400 input tokens (160 of them read from a cache), 40 output tokens: "
                      "for each statement, 2.0 calls and 200 input tokens.", ran.out)

    def test_a_statement_two_pairs_share_is_explored_once(self):
        ran = run()
        self.assertEqual(len(ran.sent("user")), 2)
        self.assertEqual([k["statement"] for k in ran.kept], ["s10", "s12"])

    def test_the_judge_is_told_to_search_by_the_arrow_it_is_looking_to_write(self):
        ran = run()
        system, tool = ran.sent("system")[0], ran.sent("tool")[0]
        for arrow in ("cause-by", "result-of", "enabled-by", "implem", "repl", "withdraws"):
            self.assertIn(f'- "{arrow}": ', system)
        self.assertIn("so you must search", system)
        self.assertIn("Start by going through the six arrows.", system)
        self.assertIn("written out as you suppose it was said", system)
        self.assertIn("You have 6 searches.", system)
        self.assertEqual(tool["name"], "search_memory")
        self.assertEqual(tool["parameters"]["properties"]["arrow"]["enum"],
                         ["cause-by", "result-of", "enabled-by", "implem", "repl", "withdraws"])
        self.assertEqual(tool["parameters"]["required"], ["arrow", "earlier_statement"])
        self.assertEqual(sorted(tool["parameters"]["properties"]), ["arrow", "earlier_statement"])
        self.assertIs(tool["parameters"]["additionalProperties"], False)
        self.assertEqual(ran.sent("effort"), ["medium"])

    def test_it_is_shown_the_new_statement_and_the_five_before_it(self):
        user = run().sent("user")[1]
        self.assertIn("The new statement, by Ana:\nNobody could afford the deposit, so that is off.", user)
        self.assertIn("- Ana: Lovely weather today.", user)
        self.assertIn("Filler number 7 about gardening.", user)
        self.assertNotIn("Filler number 6 about gardening.", user)

    def test_only_what_lies_beyond_the_window_can_be_found(self):
        # s11 is inside s12's window, and s12 comes after s10: neither is
        # there to find. s2 lies beyond both windows.
        script = {
            "so that is off": [{"searches": [["cause-by", "lovely weather"]]}, {"answer": []}],
            "piano is tuned": [{"searches": [["cause-by", "off"], ["cause-by", "landlord"]]}, {"answer": []}],
        }
        found = [[hit["text"] for hit in json.loads(r)] for r in run(script).sent("result")]
        # s10 is read first: its two searches, then s12's one.
        self.assertEqual(found, [[], ["Nobody could afford the deposit that the landlord wanted last year."], []])

    def test_a_statement_is_shown_under_an_id_that_says_nothing_of_it(self):
        ran = run()
        hit = json.loads(ran.sent("result")[0])[0]
        self.assertEqual(hit, {"id": explore.handle("s4"), "said_by": "Ana",
                               "text": "Someone should call the piano tuner before spring."})
        self.assertRegex(hit["id"], r"^M[0-9a-f]{10}$")

    def test_an_answer_with_no_search_behind_it_is_asked_for_again(self):
        script = {"so that is off": [
            {"answer": []},
            {"searches": [["withdraws", "rent hall concert"]]},
            {"answer": [["rent the hall", "withdraws"]]},
        ]}
        ran = run(script, pairs=PLAN)
        self.assertEqual(ran.sent("said"), [explore.NOT_SEARCHED])
        self.assertIn("Told to search before its answer was taken: 1 statements. Never searched: 0.", ran.out)
        self.assertIn("- s12 withdraws s1", ran.out)

    def test_a_judge_that_never_searches_writes_nothing(self):
        # It names the right statement, and has not found it.
        answer = {"text": json.dumps({"arrows": [{"to": explore.handle("s1"), "arrow": "withdraws"}]})}
        ran = run({"so that is off": [answer, answer]}, pairs=PLAN)
        self.assertEqual(ran.returncode, 0, ran.err)
        self.assertEqual(ran.sent("said"), [explore.NOT_SEARCHED])
        self.assertIn("Told to search before its answer was taken: 1 statements. Never searched: 1.", ran.out)
        self.assertIn("Arrows written in all: 0.", ran.out)
        self.assertIn("or not one of the six: 1.", ran.out)
        self.assertEqual(table(ran.out, "### Each pair"), [["plan", "history", "11", "not found", "no", "none"]])

    def test_searches_past_the_allowance_are_not_made(self):
        script = {"so that is off": [
            {"searches": [["withdraws", "rent hall concert"], ["cause-by", "landlord deposit"]]},
            {"answer": [["rent the hall", "withdraws"], ["landlord", "cause-by"]]},
        ]}
        ran = run(script, extra=("--window", "5", "--searches", "1"))
        self.assertEqual(ran.sent("result")[1], explore.NO_SEARCHES_LEFT)
        self.assertIn("Searches made: withdraws 1.", ran.out)
        self.assertIn("You have 1 searches.", ran.sent("system")[0])
        # The second search was not made, so what it would have found
        # cannot be given an arrow.
        self.assertIn("or not one of the six: 1.", ran.out)
        self.assertEqual(table(ran.out, "statements explored")[-2:], [
            ["came up in a search the judge made", "1", "0"],
            ["was given an arrow by the judge", "1", "0"],
        ])

    def test_a_judge_that_goes_on_asking_is_stopped(self):
        script = {"so that is off": [{"searches": [["cause-by", "landlord"]]}] * 40}
        ran = run(script, pairs=PLAN, extra=("--window", "5", "--searches", "2"))
        self.assertEqual(ran.returncode, 0, ran.err)
        self.assertIn("6 calls,", ran.out)
        self.assertIn("Searches made: cause-by 2.", ran.out)
        self.assertIn("Arrows written in all: 0.", ran.out)

    def test_a_search_names_one_of_the_six_arrows_or_is_not_made(self):
        script = {"so that is off": [
            {"searches": [["sim", "landlord deposit"]]},
            {"searches": [["cause-by", "landlord deposit"]]},
            {"answer": []},
        ]}
        ran = run(script, pairs=PLAN)
        self.assertEqual(ran.sent("result")[0], explore.NOT_AN_ARROW)
        self.assertIn("Searches made: cause-by 1.", ran.out)

    def test_an_arrow_to_a_statement_no_search_returned_is_not_taken(self):
        script = {"so that is off": [
            {"searches": [["cause-by", "landlord deposit"]]},
            {"text": json.dumps({"arrows": [{"to": explore.handle("s1"), "arrow": "withdraws"}]})},
        ]}
        ran = run(script, pairs=PLAN)
        self.assertIn("Arrows written in all: 0.", ran.out)
        self.assertIn("or not one of the six: 1.", ran.out)

    def test_an_arrow_that_is_not_one_of_the_six_is_not_taken(self):
        script = {"so that is off": [
            {"searches": [["withdraws", "rent hall concert"]]},
            {"answer": [["rent the hall", "same-memory"]]},
        ]}
        ran = run(script, pairs=PLAN)
        self.assertEqual(table(ran.out, "### Each pair"), [["plan", "history", "11", "not found", "yes", "none"]])
        self.assertIn("or not one of the six: 1.", ran.out)

    def test_an_answer_that_is_not_json_writes_nothing(self):
        script = {"so that is off": [{"searches": [["withdraws", "rent hall"]]}, {"text": "I think it is the hall."}]}
        ran = run(script, pairs=PLAN)
        self.assertEqual(ran.returncode, 0, ran.err)
        self.assertIn("Arrows written in all: 0.", ran.out)

    def test_an_arrow_to_a_control_is_a_wrong_arrow(self):
        script = {"so that is off": [
            {"searches": [["repl", "nobody afford deposit"]]},
            {"answer": [["landlord", "repl"]]},
        ]}
        ran = run(script)
        self.assertEqual(table(ran.out, "statements explored")[-1], ["was given an arrow by the judge", "0", "1"])
        self.assertIn("To a control: 1.", ran.out)
        self.assertIn("An arrow to a control or to --also is a wrong arrow.", ran.out)
        self.assertIn("- s12 repl s2 (a control)", ran.out)

    def test_unrelated_material_is_searched_too_and_an_arrow_to_it_is_wrong(self):
        also = [event("x1", {"text": "Our landlord raised the deposit again."}, "Zed")]
        script = {"so that is off": [
            {"searches": [["cause-by", "landlord raised deposit"]]},
            {"answer": [["raised the deposit", "cause-by"]]},
        ]}
        ran = run(script, pairs=PLAN, also=also)
        self.assertIn("The memory searched held 7 to 7 statements, 1 of them from --also.", ran.out)
        first = json.loads(ran.sent("result")[0])[0]
        self.assertEqual((first["said_by"], first["text"]), ("Zed", "Our landlord raised the deposit again."))
        self.assertIn("Arrows written in all: 1. To a statement of its own history: 0. To a control: 0. "
                      "To a statement of --also: 1.", ran.out)
        self.assertIn("- s12 cause-by also:extra.jsonl:x1 (--also)", ran.out)

    def test_an_arrow_to_a_statement_the_pairs_do_not_name_is_not_judged(self):
        script = {"so that is off": [
            {"searches": [["cause-by", "filler gardening"]]},
            {"answer": [["number 3", "cause-by"]]},
        ]}
        ran = run(script, pairs=PLAN)
        self.assertIn("To a statement the pairs do not name with it: 1.", ran.out)
        self.assertIn("is not judged here", ran.out)
        self.assertIn("- s12 cause-by s3 (not named)", ran.out)
        self.assertEqual(table(ran.out, "statements explored")[-1], ["was given an arrow by the judge", "0"])

    def test_it_counts_what_the_judge_ended_of_what_a_history_undid(self):
        # s1 and s6 lie beyond s12's window. The history undoes s1, and s6
        # only looks undone.
        plan = [{"id": "plan", "statements": ["s1", "s6", "s12"], "undone": ["s1"], "stands": ["s6"]}]
        script = {"so that is off": [
            {"searches": [["withdraws", "rent hall concert"], ["repl", "filler gardening"]]},
            {"answer": [["rent the hall", "withdraws"]]},
        ]}
        ran = run(script, pairs=plan)
        self.assertIn("1 statements explored, the later one of 1 pairs more than 5 apart.", ran.out)
        self.assertIn("Undone statements an explored statement of their history could reach: 1. "
                      "Ended by an arrow: 1.", ran.out)
        self.assertIn("Statements that only look undone, in the same reach: 1. Ended by an arrow, wrongly: 0.", ran.out)
        # s1 is not the statement just before s12 in its history, and is of it all the same.
        self.assertIn("- s12 withdraws s1 (its history)", ran.out)
        script["so that is off"][1] = {"answer": [["number 6", "repl"], ["rent the hall", "cause-by"]]}
        ran = run(script, pairs=plan)
        # An arrow that does not end a statement leaves it standing.
        self.assertIn("Ended by an arrow: 0.", ran.out)
        self.assertIn("Ended by an arrow, wrongly: 1.", ran.out)

    def test_histories_are_counted_by_label_where_pairs_carry_one(self):
        pairs = [{**PAIRS[0], "label": "dropped"}, PAIRS[1], {**PAIRS[2], "label": "carried out"}]
        ran = run(pairs=pairs)
        self.assertEqual(table(ran.out, "| Histories labelled"), [["dropped", "1", "1", "1"],
                                                                  ["carried out", "1", "1", "1"]])
        self.assertNotIn("Histories labelled", run().out)

    def test_a_search_with_no_input_finds_nothing_and_is_not_made(self):
        driver = DRIVER.replace('"input": {"arrow": arrow, "earlier_statement": query}', '"input": None')
        ran = run(pairs=PLAN, driver=driver)
        self.assertEqual(ran.returncode, 0, ran.err)
        self.assertEqual(ran.sent("result")[0], explore.NOT_AN_ARROW)
        self.assertIn("Searches made: none.", ran.out)

    def test_a_search_with_no_earlier_statement_is_not_made(self):
        for statement in (None, "  ", ["rent", "hall"], 7):
            given = {"arrow": "withdraws"} if statement is None else {"arrow": "withdraws",
                                                                    "earlier_statement": statement}
            driver = DRIVER.replace('"input": {"arrow": arrow, "earlier_statement": query}', f'"input": {given!r}')
            ran = run(pairs=PLAN, driver=driver)
            self.assertEqual(ran.returncode, 0, ran.err)
            self.assertEqual(ran.sent("result")[0], explore.NO_STATEMENT, statement)
            self.assertIn("Searches made: none.", ran.out)
            self.assertIn("Never searched: 1.", ran.out)

    def test_an_arrow_of_the_wrong_shape_is_not_taken(self):
        reply = {"arrows": [{"to": [], "arrow": "withdraws"}, {"to": {}, "arrow": "withdraws"},
                            {"to": explore.handle("s1"), "arrow": ["withdraws"]}, "s1"]}
        script = {"so that is off": [{"searches": [["withdraws", "rent hall concert"]]}, {"text": json.dumps(reply)}]}
        ran = run(script, pairs=PLAN)
        self.assertEqual(ran.returncode, 0, ran.err)
        self.assertIn("or not one of the six: 4.", ran.out)
        # Nor does a search whose arrow is a list stop the run.
        driver = DRIVER.replace('"input": {"arrow": arrow,', '"input": {"arrow": [arrow],')
        ran = run(pairs=PLAN, driver=driver)
        self.assertEqual(ran.returncode, 0, ran.err)
        self.assertEqual(ran.sent("result")[0], explore.NOT_AN_ARROW)

    def test_two_files_of_one_name_are_both_searched(self):
        def one(source, text):
            return [event("x", {"text": text}, source=source)]

        script = {"so that is off": [{"searches": [["cause-by", "landlord deposit"]]}, {"answer": []}]}
        ran = run(script, pairs=PLAN, also=one("a", "The landlord moved."), more=one("b", "A deposit was paid."))
        self.assertEqual(ran.returncode, 0, ran.err)
        self.assertIn("2 of them from --also.", ran.out)
        self.assertEqual(sorted(hit["text"] for hit in json.loads(ran.sent("result")[0]))[:2],
                         ["A deposit was paid.", "Nobody could afford the deposit that the landlord wanted last year."])

    def test_events_that_share_an_external_id_are_not_merged(self):
        records = export()
        for record in records:
            if record["record_kind"] == "event":
                record["key"]["source_ns"] = "slack/T01"
            if record["record_kind"] == "event" and record["event_id"] == "e-s12":
                record["key"] = {"scope": "demo", "source_ns": "slack/T02", "external_id": "s7"}
            if record["record_kind"] == "chunk" and record["event_id"] == "e-s12":
                record["text"] = "FUTURE_ONLY"
        ran = run({}, records=records, pairs=[{"id": "p", "earlier": "s1", "later": "s10"}])
        self.assertEqual(ran.returncode, 0, ran.err)
        user = ran.sent("user")[0]
        self.assertIn("Filler number 7 about gardening.", user)
        self.assertNotIn("FUTURE_ONLY", user)
        ran = run({}, records=records, pairs=[{"id": "p", "earlier": "s1", "later": "s7"}])
        self.assertNotEqual(ran.returncode, 0)
        self.assertIn("2 events of scope demo have the external_id s7", ran.err)

    def test_a_damaged_export_or_also_file_stops_it(self):
        ran = run(records=[])
        self.assertNotEqual(ran.returncode, 0)
        self.assertIn("holds no events", ran.err)
        ran = run(pairs=PLAN, also=["not an event"])
        self.assertNotEqual(ran.returncode, 0)
        self.assertIn("line 1 is not an event", ran.err)

    def test_a_line_that_is_not_a_whole_event_stops_it_and_says_what_is_missing(self):
        good = event("x", {"text": "Fine."})
        call = {"tool": "log", "input": {}, "output": "ok"}
        for bad, missing in (
            ({}, "scope"),
            ({**good, "external_id": 7}, "external_id"),
            ({**good, "content": {}}, "content"),
            ({**good, "content": {"text": 5}}, "content.text"),
            ({**good, "content": {"tool_call": {**call, "output": None}}}, "content.tool_call.output"),
            ({**good, "actor": "Zed"}, "actor"),
            ({**good, "actor": {"id": "Zed"}}, "actor.kind is missing"),
            ({**good, "actor": {"id": "Zed", "kind": ""}}, "actor.kind"),
            ({**good, "occurred_at": {"at": "2026-10-26T12:00:00Z"}}, "occurred_at.precision is missing"),
            ({**good, "occurred_at": {"precision": "instant"}}, "occurred_at needs"),
            ({**good, "occurred_at": {"at": "yesterday", "precision": "day"}}, "occurred_at.at"),
            ({**good, "structure": {"reply_to": {}}}, "structure.reply_to.external_id is missing"),
            ({**good, "structure": {"mood": "x"}}, "structure has a field"),
            ({**good, "content": {"json": 9007199254740993}}, "content.json"),
            ({**good, "content": {"text": "   "}}, "content is empty"),
            ({**good, "occurred_at": {"at": "0000-01-01T00:00:00+01:00", "precision": "day"}},
             "occurred_at.at falls outside"),
        ):
            ran = run(pairs=PLAN, also=[good, bad])
            self.assertNotEqual(ran.returncode, 0, bad)
            self.assertIn("extra.jsonl, line 2 is not an event", ran.err, bad)
            self.assertIn(f": {missing}", ran.err, bad)

    def test_times_are_taken_and_refused_as_the_engine_does(self):
        instant = explore.events.instant
        # A leap second ends a month in UTC, and is the instant before it.
        for given, same_as in (("2016-12-31T23:59:60Z", "2016-12-31T23:59:59.999999999Z"),
                               ("2016-12-31T23:59:60.5Z", "2016-12-31T23:59:59.999999999Z"),
                               ("2017-01-01T00:59:60+01:00", "2016-12-31T23:59:59.999999999Z"),
                               ("0000-02-29T23:59:60Z", "0000-02-29T23:59:59.999999999Z"),
                               ("9999-12-31T23:59:60Z", "9999-12-31T23:59:59.999999999Z"),
                               # Any one ASCII character may stand between date and time.
                               ("2016-12-31_23:59:59Z", "2016-12-31T23:59:59Z")):
            self.assertEqual(instant(given), instant(same_as), given)
        for refused in ("2016-12-30T23:59:60Z", "2016-12-31T22:59:60Z", "2016-12-31T23:59:60+01:00",
                        "2016-12-31T23:59:61Z", "2016-12-31\u00e923:59:59Z", "2016-12-3123:59:59Z"):
            with self.assertRaises(explore.events.Refused, msg=refused):
                instant(refused)

    def test_an_also_event_at_a_leap_second_is_searched(self):
        also = [{**event("leap", {"text": "Invoice at the harbor."}),
                 "occurred_at": {"at": "2016-12-31T23:59:60Z", "precision": "second"}}]
        ran = run(pairs=PLAN, also=also)
        self.assertEqual(ran.returncode, 0, ran.err)
        self.assertIn("1 of them from --also.", ran.out)

    def test_an_export_from_year_0000_is_explored(self):
        records = export()
        records[0]["time_at"] = "0000-01-02T12:00:00Z"
        ran = run(records=records, pairs=PLAN)
        self.assertEqual(ran.returncode, 0, ran.err)

    def test_an_object_led_by_serde_jsons_own_name_is_refused_as_ingest_refuses_it(self):
        # Since the pinned serde_json, ingest refuses such an object wherever
        # it stands below the event's own, and takes the name anywhere else.
        raw = "$serde_json::private::RawValue"
        good = event("x", {"text": "Fine."})
        led = {raw: "0"}
        record = {"system": "a", "object_type": "b", "object_key": "c", "action": "d", "changed_fields": led}
        for bad in (
            {**good, "x_extension": led},
            {**good, "content": {"json": led}},
            {**good, "content": {"json": [{"a": {raw: 0, "b": 1}}]}},
            {**good, "content": {"tool_call": {"tool": "t", "input": led, "output": "o"}}},
            {**good, "structure": {"record": record}},
        ):
            with self.assertRaisesRegex(explore.events.Refused, "reserved name", msg=bad):
                explore.events.read(json.dumps(bad))
        for fine in (
            {raw: "0", **good},
            {**good, "x_extension": {"a": 1, raw: "0"}},
            {**good, "content": {"json": {"a": raw}}},
            {**good, "content": {"text": raw}},
        ):
            explore.events.read(json.dumps(fine))

    def test_json_is_written_as_the_store_writes_it(self):
        # RFC 8785, as `core-memory ingest` stored these.
        for given, stored in (("0.00001", "0.00001"), ("1e-7", "1e-7"), ("1.0", "1"), ("-0.0", "0"),
                              ("123.456", "123.456"), ("5e-324", "5e-324"), ("1.5e-9", "1.5e-9"),
                              ("100000000000000.5", "100000000000000.5")):
            self.assertEqual(explore.events.canonical(json.loads(given)), stored, given)
        self.assertEqual(explore.events.canonical({"b": [True, None], "a": "\u00e9\n"}),
                         '{"a":"\u00e9\\n","b":[true,null]}')

    def test_json_content_and_tool_calls_are_searched_as_the_store_holds_them(self):
        also = [
            event("j", {"json": {"note": "landlord deposit", "amount": 5}}),
            event("c", {"tool_call": {"tool": "log", "input": {"job": "landlord"}, "output": "deposit paid"}}),
        ]
        script = {"so that is off": [{"searches": [["cause-by", "landlord deposit"]]}, {"answer": []}]}
        ran = run(script, pairs=PLAN, also=also)
        self.assertEqual(ran.returncode, 0, ran.err)
        self.assertIn("2 of them from --also.", ran.out)
        texts = [hit["text"] for hit in json.loads(ran.sent("result")[0])]
        self.assertIn('{"amount":5,"note":"landlord deposit"}', texts)
        self.assertIn('{"job":"landlord"}\ndeposit paid', texts)

    def test_a_statement_of_the_export_is_never_taken_for_one_of_also(self):
        # The export's s1 goes by the very name an --also event would get.
        records = export()
        for record in records:
            if record["record_kind"] == "event" and record["event_id"] == "e-s1":
                record["key"]["external_id"] = "also:extra.jsonl:x"
        script = {"number 3": [
            {"searches": [["withdraws", "copper lantern"]]},
            {"answer": [["Copper lantern", "withdraws"]]},
        ]}
        ran = run(script, records=records, also=[event("x", {"text": "Copper lantern fixture."})],
                  extra=("--window", "1"), pairs=[{"id": "plan", "earlier": "also:extra.jsonl:x", "later": "s3"}])
        self.assertEqual(ran.returncode, 0, ran.err)
        # s1, the one more than a window before s3, and the --also event.
        self.assertIn("held 2 to 2 statements, 1 of them from --also.", ran.out)
        self.assertIn("We will rent the hall", ran.sent("user")[0])
        self.assertNotIn("Copper lantern", ran.sent("user")[0])
        self.assertIn("To a statement of its own history: 0. To a control: 0. To a statement of --also: 1.", ran.out)
        self.assertEqual(table(ran.out, "statements explored")[-1], ["was given an arrow by the judge", "0"])

    def test_a_history_that_undoes_nothing_gives_no_count_of_it(self):
        self.assertNotIn("Undone statements", run().out)

    def test_it_prints_ids_and_counts_and_never_text(self):
        ran = run()
        for word in ("landlord", "concert", "piano", "deposit", "rent hall", "Ana"):
            self.assertNotIn(word, ran.out)
        # What the judge asked and answered is kept apart, with --out.
        self.assertEqual(ran.kept[1]["searches"][0],
                         {"arrow": "withdraws", "query": "rent hall concert", "returned": ["s1"]})
        self.assertEqual(ran.kept[1]["arrows"], [{"to": "s1", "arrow": "withdraws"}])

    def test_pairs_within_the_window_are_not_explored(self):
        ran = run(extra=())
        self.assertEqual(ran.returncode, 0, ran.err)
        self.assertIn("No pair lies more than 48 statements apart, so there is nothing to look for.", ran.out)
        self.assertEqual(ran.sent("user"), [])

    def test_it_asks_for_a_model_and_one_source_of_pairs(self):
        ran = run(model=False)
        self.assertNotEqual(ran.returncode, 0)
        self.assertIn("give --model", ran.err)
        ran = run(pairs=None)
        self.assertNotEqual(ran.returncode, 0)
        self.assertIn("give --cases, --journal or --pairs", ran.err)

    def test_a_driver_of_your_own_must_be_a_driver(self):
        ran = run(driver="x = 1\n")
        self.assertNotEqual(ran.returncode, 0)
        self.assertIn("defines no `Driver`", ran.err)
        ran = run(driver="class Driver:\n    def begin(self): pass\n    def say(self): pass\n")
        self.assertNotEqual(ran.returncode, 0)
        self.assertIn("has no turn, results", ran.err)

    def test_it_runs_on_the_working_log(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "events.jsonl"
            subprocess.run([sys.executable, "-I", str(TO_EVENTS), str(JOURNAL), "log", str(out)],
                           capture_output=True, text=True, check=True)
            events = [json.loads(line) for line in out.read_text(encoding="utf-8").splitlines()]
        records = []
        for n, e in enumerate(events, 1):
            records.append({"record_kind": "event", "event_id": f"e{n}", "seq": n, "time_at": e["occurred_at"]["at"],
                            "chunk_count": 1, "key": {"scope": "log", "external_id": e["external_id"]},
                            "actor": e["actor"]})
            records.append({"record_kind": "chunk", "chunk_id": f"c{n}", "event_id": f"e{n}", "ordinal": 0,
                            "text": e["content"]["text"]})
        with open(JOURNAL, "rb") as f:
            journal = tomllib.load(f)
        pos = {e["external_id"]: i for i, e in enumerate(events)}
        far = [(a, b) for h in journal["history"] for a, b in zip(h["statements"], h["statements"][1:])
               if pos[b] - pos[a] > 48]
        far += [(c["a"], c["b"]) for c in journal["control"] if pos[c["b"]] - pos[c["a"]] > 48]
        laters = {b for _, b in far}
        # A judge with no script answers at once, is told to search, and
        # answers again.
        ran = run({}, records=records, journal=JOURNAL, extra=())
        self.assertEqual(ran.returncode, 0, ran.err)
        self.assertTrue(far)
        self.assertIn(f"{len(laters)} statements explored, the later one of {len(far)} pairs more than 48 apart.",
                      ran.out)
        self.assertIn(f"Told to search before its answer was taken: {len(laters)} statements. "
                      f"Never searched: {len(laters)}.", ran.out)
        self.assertEqual(len(ran.sent("user")), len(laters))
        self.assertIn("Undone statements an explored statement of their history could reach:", ran.out)


if __name__ == "__main__":
    unittest.main()
