"""Checks for recover.py, on a synthetic export: no PostgreSQL, model or
network.

    python3 -I eval/trace/test_recover.py
"""

import json
import subprocess
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
RECOVER = HERE / "recover.py"
JOURNAL = HERE / "journal.toml"
TO_EVENTS = HERE / "journal_to_events.py"

# Twelve statements. The plan is made in s1 and dropped in s12, in other
# words; s2 repeats s12's words and has nothing to do with it; s11 is the
# small talk just before s12.
TEXT = {
    "s1": "We will rent the hall on Elm Street for the spring concert.",
    "s2": "Nobody could afford the deposit that the landlord wanted last year.",
    "s11": "Lovely weather today.",
    "s12": "Nobody could afford the deposit, so that is off.",
}


def export(arrows=(), groups=(), scope="demo"):
    """Statements s1..s12 in time order, `arrows` between them (from, to,
    and the arrow's name when it is not `repl`), and for each of `groups` a
    group bead with an arrow to every member."""
    records = []
    for n in range(1, 13):
        name = f"s{n}"
        records.append(
            {"record_kind": "event", "event_id": f"e-{name}", "seq": n, "time_at": f"2024-01-{n:02d}T09:00:00Z",
             "chunk_count": 1, "key": {"scope": scope, "external_id": name}}
        )
        records.append(
            {"record_kind": "chunk", "chunk_id": f"c-{name}", "event_id": f"e-{name}", "ordinal": 0,
             "text": TEXT.get(name, f"Filler number {n} about gardening.")}
        )
    for a, b, *name in arrows:
        records.append({"record_kind": "edge", "arrow": name[0] if name else "repl",
                        "from_bead": f"c-{a}", "to_bead": f"c-{b}"})
    for i, members in enumerate(groups):
        records.append({"record_kind": "bead", "bead_kind": "group", "bead_id": f"g-{i}"})
        for m in members:
            records.append({"record_kind": "edge", "arrow": "consists", "from_bead": f"g-{i}", "to_bead": f"c-{m}"})
    return records


def run(records, pairs=None, cases=None, hits=None, extra=(), journal=None):
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        (tmp / "export.jsonl").write_text("".join(json.dumps(r) + "\n" for r in records), encoding="utf-8")
        args = [sys.executable, "-I", str(RECOVER), str(tmp / "export.jsonl"), *extra]
        if pairs is not None:
            (tmp / "pairs.json").write_text(json.dumps(pairs), encoding="utf-8")
            args += ["--pairs", str(tmp / "pairs.json")]
        if cases is not None:
            (tmp / "cases.toml").write_text(cases, encoding="utf-8")
            args += ["--cases", str(tmp / "cases.toml")]
        if hits is not None:
            (tmp / "hits.json").write_text(json.dumps(hits), encoding="utf-8")
            args += ["--hits", str(tmp / "hits.json")]
        if journal is not None:
            args += ["--journal", str(journal)]
        return subprocess.run(args, capture_output=True, text=True, check=False)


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


def journal_events():
    """The working log as events, by its own converter."""
    with tempfile.TemporaryDirectory() as tmp:
        out = Path(tmp) / "events.jsonl"
        done = subprocess.run([sys.executable, "-I", str(TO_EVENTS), str(JOURNAL), "log", str(out)],
                              capture_output=True, text=True, check=True)
        return done.stdout, [json.loads(line) for line in out.read_text(encoding="utf-8").splitlines()]


PLAN = [{"id": "plan", "earlier": "s1", "later": "s12"}]


class Recover(unittest.TestCase):
    def test_an_arrow_brings_back_what_search_and_nearness_do_not(self):
        done = run(export(arrows=[("s12", "s1")]), pairs=PLAN)
        self.assertEqual(done.returncode, 0, done.stderr)
        # allowed, search, near, search and near, arrows, arrows then both
        self.assertEqual(table(done.stdout, "Looking back")[0], ["3", "0", "0", "0", "1", "1"])
        self.assertEqual(table(done.stdout, "Looking forward")[0], ["3", "0", "0", "0", "1", "1"])
        self.assertIn("- plan: s1 and s12, 11 apart, arrows 1, search -", done.stdout)

    def test_no_arrow_and_nothing_is_brought_back(self):
        done = run(export(), pairs=PLAN)
        self.assertEqual(table(done.stdout, "Looking back")[2], ["10", "0", "0", "0", "0", "0"])
        self.assertIn("arrows -, search -", done.stdout)

    def test_two_statements_of_one_group_are_two_steps_apart(self):
        done = run(export(groups=[("s1", "s12")]), pairs=PLAN)
        self.assertEqual(table(done.stdout, "Looking back")[0], ["3", "0", "0", "0", "1", "1"])
        self.assertIn("arrows 2, search -", done.stdout)

    def test_nearer_arrows_use_the_allowance_first(self):
        # s12 has arrows to s8, s9 and s10 as well: with three allowed, the
        # one eleven statements back is left out, and with five it is in.
        arrows = [("s12", "s1"), ("s12", "s8"), ("s12", "s9"), ("s12", "s10")]
        rows = table(run(export(arrows=arrows), pairs=PLAN).stdout, "Looking back")
        self.assertEqual(rows[0], ["3", "0", "0", "0", "0", "0"])
        self.assertEqual(rows[1], ["5", "0", "0", "0", "1", "1"])

    def test_search_finds_shared_words_and_fills_what_arrows_leave(self):
        pairs = [{"id": "echo", "earlier": "s2", "later": "s12"}]
        rows = table(run(export(), pairs=pairs).stdout, "Looking back")
        self.assertEqual(rows[0], ["3", "1", "0", "1", "0", "1"])

    def test_search_and_nearness_in_turn_find_what_either_does(self):
        # s2 shares s12's words and is ten statements back; s11 is next to
        # s12 and shares none. Search finds one, nearness the other, and the
        # two in turn find both with the same three allowed.
        pairs = [{"id": "echo", "earlier": "s2", "later": "s12"}, {"id": "talk", "earlier": "s11", "later": "s12"}]
        rows = table(run(export(), pairs=pairs).stdout, "Looking back")
        self.assertEqual(rows[0][:4], ["3", "1", "1", "2"])

    def test_looking_back_never_returns_a_later_statement(self):
        # s11 is next to s12 and after s2: looking forward from s2 it is not
        # within three, and looking back from s12 it is.
        pairs = [{"id": "talk", "earlier": "s11", "later": "s12"}, {"id": "far", "earlier": "s2", "later": "s11"}]
        out = run(export(), pairs=pairs).stdout
        self.assertEqual(table(out, "Looking back")[0][2], "1")
        self.assertEqual(table(out, "Looking forward")[0][2], "1")

    def test_a_control_the_arrows_join_is_named(self):
        pairs = PLAN + [{"id": "not-these", "earlier": "s2", "later": "s12", "kind": "control"}]
        out = run(export(arrows=[("s12", "s2")]), pairs=pairs).stdout
        self.assertIn("**Controls an arrow joins:** 1 of 1: not-these.", out)
        self.assertIn("1 pairs and 1 controls", out)

    def test_a_control_reached_through_a_third_statement_is_told_apart(self):
        pairs = PLAN + [{"id": "not-these", "earlier": "s2", "later": "s12", "kind": "control"}]
        out = run(export(arrows=[("s12", "s5"), ("s5", "s2")]), pairs=pairs).stdout
        self.assertIn("**Controls an arrow joins:** 0 of 1.", out)
        self.assertIn("**Controls the arrows reach within two steps:** 1 of 1: not-these.", out)

    def test_a_real_search_replaces_the_word_ranking(self):
        done = run(export(), pairs=PLAN, hits={"s12": ["s1"], "s1": ["s12"]})
        self.assertIn("Search: the ranking given with --hits.", done.stdout)
        self.assertEqual(table(done.stdout, "Looking back")[0], ["3", "1", "0", "1", "0", "1"])

    def test_a_statement_a_search_returns_twice_takes_one_place(self):
        done = run(export(), pairs=PLAN, hits={"s12": ["s2", "s2", "s1"]}, extra=["--budgets", "1,2"])
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual([row[1] for row in table(done.stdout, "Looking back")[:2]], ["0", "1"])
        self.assertIn("search 2", done.stdout)

    def test_a_ranking_of_the_wrong_shape_is_not_scored(self):
        for hits in ({"s12": "s1"}, {"s12": [1]}, {"s12": None}, ["s1"]):
            done = run(export(), pairs=PLAN, hits=hits)
            self.assertNotEqual(done.returncode, 0, hits)
            self.assertIn("is not a ranking", done.stderr, hits)
            self.assertEqual(done.stdout, "", hits)

    def test_pairs_are_taken_from_the_hard_cases(self):
        cases = """
[[thread]]
id = "T"
[[thread.message]]
id = "s1"
text = "x"
[[thread.message]]
id = "s12"
text = "y"
[[thread.message]]
id = "s2"
text = "z"
[[thread.pair]]
a = "s12"
b = "s1"
expect = ["ends"]
[[thread.pair]]
a = "s12"
b = "s2"
expect = ["none"]
[[thread.pair]]
a = "s2"
b = "s1"
not = ["ends"]
"""
        out = run(export(arrows=[("s12", "s1")]), cases=cases).stdout
        # The third pair says only what the two are not, so it is neither.
        self.assertIn("1 pairs and 1 controls", out)
        self.assertIn("- T#1: s1 and s12, 11 apart, arrows 1", out)

    def test_bands_split_by_how_far_apart(self):
        out = run(export(arrows=[("s12", "s1")]), pairs=PLAN, extra=["--bands", "5"]).stdout
        rows = table(out, "By how far apart")
        self.assertEqual(rows[0][:2], ["1 to 5", "0"])
        self.assertEqual(rows[1][:2], ["more than 5", "1"])

    def test_it_asks_for_one_source_of_pairs(self):
        done = run(export())
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("give --cases, --journal or --pairs", done.stderr)

    def test_a_history_of_three_is_whole_when_both_earlier_statements_come_back(self):
        # s1, then s6, then s12. With an arrow at each step, s12 reaches s6
        # in one and s1 in two.
        plan = [{"id": "plan", "statements": ["s1", "s6", "s12"]}]
        out = run(export(arrows=[("s12", "s6"), ("s6", "s1")]), pairs=plan).stdout
        self.assertIn("2 pairs and 0 controls", out)
        self.assertIn("- plan#1: s1 and s6, 5 apart, arrows 1", out)
        self.assertIn("- plan#2: s6 and s12, 6 apart, arrows 1", out)
        self.assertIn("was brought back, of 1. In brackets, the earlier statements brought back, of 2:", out)
        rows = table(out, "### Whole histories")
        # Nearness reaches s6 with ten allowed and never s1.
        self.assertEqual(rows[0], ["3", "0 (0)", "0 (0)", "0 (0)", "1 (2)", "1 (2)"])
        self.assertEqual(rows[2][:3], ["10", "0 (0)", "0 (1)"])
        # With the second arrow missing, one of the two comes back.
        out = run(export(arrows=[("s12", "s6")]), pairs=plan).stdout
        self.assertEqual(table(out, "### Whole histories")[0][4], "0 (1)")

    def test_a_history_of_two_is_a_pair_and_is_not_counted_whole(self):
        out = run(export(arrows=[("s12", "s1")]), pairs=[{"id": "plan", "statements": ["s12", "s1"]}]).stdout
        self.assertIn("- plan: s1 and s12, 11 apart, arrows 1", out)
        self.assertNotIn("Whole histories", out)

    def test_pairs_alone_give_no_table_of_whole_histories(self):
        self.assertNotIn("Whole histories", run(export(arrows=[("s12", "s1")]), pairs=PLAN).stdout)

    def test_it_counts_what_the_store_says_no_longer_stands(self):
        plan = [{"id": "plan", "statements": ["s1", "s6", "s12"], "undone": ["s1"], "stands": ["s6"]}]
        # s12 replaces s1, and no more is said of s6.
        out = run(export(arrows=[("s12", "s1"), ("s12", "s6", "leads to")]), pairs=plan).stdout
        self.assertIn("- Undone, and the store says so: 1 of 1: s1 (ended).", out)
        self.assertNotIn("the store does not say", out)
        self.assertIn("- Still stands, and the store says otherwise: 0 of 1.", out)
        self.assertIn("- Marked by the store and named in neither list: none.", out)

    def test_an_ending_marks_what_it_points_at_and_a_dispute_marks_both(self):
        plan = [{"id": "plan", "statements": ["s1", "s6", "s12"], "undone": ["s1"], "stands": ["s6"]}]
        # The arrow runs the wrong way for s1, and a dispute is opened
        # between s6 and s11.
        out = run(export(arrows=[("s1", "s12"), ("s11", "s6", "!contradicts")]), pairs=plan).stdout
        self.assertIn("- Undone, and the store says so: 0 of 1.", out)
        self.assertIn("- Undone, and the store does not say: s1.", out)
        self.assertIn("- Still stands, and the store says otherwise: 1 of 1: s6 (in dispute).", out)
        self.assertIn("- Marked by the store and named in neither list: s11 (in dispute), s12 (ended).", out)

    def test_a_dispute_is_closed_once_either_side_is_ended(self):
        plan = [{"id": "plan", "statements": ["s1", "s6", "s12"], "undone": ["s6"], "stands": ["s1"]}]
        out = run(export(arrows=[("s6", "s1", "!contradicts"), ("s12", "s6")]), pairs=plan).stdout
        self.assertIn("- Undone, and the store says so: 1 of 1: s6 (ended).", out)
        self.assertIn("- Still stands, and the store says otherwise: 0 of 1.", out)

    def test_what_an_erased_statement_ended_stays_ended(self):
        # The export keeps the arrow of an erased statement, and not its text.
        plan = [{"id": "plan", "statements": ["s1", "s12"], "undone": ["s1"]}]
        out = run(export(arrows=[("gone", "s1")]), pairs=plan).stdout
        self.assertIn("- Undone, and the store says so: 1 of 1: s1 (ended).", out)
        # A dispute with an erased statement is not open: it is not current.
        out = run(export(arrows=[("gone", "s1", "!contradicts")]), pairs=plan).stdout
        self.assertIn("- Undone, and the store says so: 0 of 1.", out)

    def test_what_its_source_revised_no_longer_stands(self):
        records = export(arrows=[("s6", "s1", "!contradicts")])
        records.append({"record_kind": "revision", "event_id": "e-s12", "revises": "e-s1"})
        plan = [{"id": "plan", "statements": ["s1", "s6", "s12"], "undone": ["s1"], "stands": ["s6"]}]
        out = run(records, pairs=plan).stdout
        self.assertIn("- Undone, and the store says so: 1 of 1: s1 (ended).", out)
        self.assertIn("- Still stands, and the store says otherwise: 0 of 1.", out)

    def test_statements_are_ordered_by_the_instant_and_not_by_its_spelling(self):
        records = export()[:6]
        for record, at in zip(records[::2], ("12:00:00Z", "12:00:00.1Z", "12:00:01Z")):
            record["time_at"] = f"2026-10-26T{at}"
        done = run(records, pairs=[{"id": "ac", "earlier": "s1", "later": "s3"}], extra=["--budgets", "1"])
        self.assertIn("- ac: s1 and s3, 2 apart", done.stdout)
        self.assertEqual(table(done.stdout, "Looking back")[0][2], "0")

    def test_every_time_an_export_can_hold_is_ordered(self):
        # Year 0000 to 9999, and nanoseconds, which a leap second is stored
        # with. The sequence numbers say the opposite order.
        records = export()[:8]
        ats = ("0000-01-02T12:00:00Z", "2016-12-31T23:59:59.999999998Z", "2016-12-31T23:59:59.999999999Z",
               "9999-12-31T23:59:59.999Z")
        for n, (record, at) in enumerate(zip(records[::2], ats)):
            record["time_at"], record["seq"] = at, 9 - n
        done = run(records, pairs=[{"id": "ad", "earlier": "s1", "later": "s4"},
                                   {"id": "bc", "earlier": "s2", "later": "s3"}])
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn("- ad: s1 and s4, 3 apart", done.stdout)
        self.assertIn("- bc: s2 and s3, 1 apart", done.stdout)

    def test_a_time_that_cannot_be_read_stops_it_and_says_so(self):
        records = export()
        records[0]["time_at"] = "yesterday"
        done = run(records, pairs=PLAN)
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("time_at must be an RFC 3339 timestamp", done.stderr)
        self.assertNotIn("Traceback", done.stderr)

    def test_an_external_id_two_events_share_must_be_named_in_full(self):
        records = export(arrows=[("s12", "s1")])
        for record in records:
            if record["record_kind"] == "event":
                record["key"]["source_ns"] = "slack/T01"
                if record["event_id"] == "e-s2":
                    record["key"] = {"scope": "demo", "source_ns": "slack/T02", "external_id": "s1"}
        done = run(records, pairs=PLAN)
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("2 events of scope demo have the external_id s1", done.stderr)
        self.assertIn("slack/T01::s1, slack/T02::s1", done.stderr)
        done = run(records, pairs=[{"id": "plan", "earlier": "slack/T01::s1", "later": "s12"}])
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn("- plan: slack/T01::s1 and s12, 11 apart, arrows 1", done.stdout)
        # A search's results name statements too.
        done = run(records, pairs=[{"id": "other", "earlier": "s3", "later": "s12"}], hits={"s12": ["s1"]})
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("have the external_id s1", done.stderr)

    def test_an_allowance_is_a_whole_number_of_one_or_more(self):
        for extra in (["--budgets=-1"], ["--budgets", "0"], ["--budgets", "three"], ["--bands", ""]):
            done = run(export(), pairs=PLAN, extra=extra)
            self.assertNotEqual(done.returncode, 0, extra)
            self.assertIn("whole numbers of 1 or more", done.stderr, extra)
            self.assertEqual(done.stdout, "", extra)

    def test_a_damaged_export_is_not_scored(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            (tmp / "pairs.json").write_text(json.dumps(PLAN), encoding="utf-8")
            whole = "".join(json.dumps(r) + "\n" for r in export())
            for text, said in ((whole + '{"truncated":', "line 25 is not a record"), ("[1]\n", "line 1 is not a record"),
                               ("", "holds no events")):
                (tmp / "export.jsonl").write_text(text, encoding="utf-8")
                done = subprocess.run([sys.executable, "-I", str(RECOVER), str(tmp / "export.jsonl"), "--pairs",
                                       str(tmp / "pairs.json")], capture_output=True, text=True, check=False)
                self.assertNotEqual(done.returncode, 0, text[-20:])
                self.assertIn(said, done.stderr)
                self.assertNotIn("truncated", done.stderr)

    def test_an_export_that_lacks_a_chunk_is_not_scored(self):
        # Every line is a record, and the last event's one chunk is not
        # there: the file was cut short between two records.
        cut = run(export()[:-1], pairs=PLAN)
        self.assertNotEqual(cut.returncode, 0)
        self.assertIn("one of its events has 0 of its chunks here, of 1", cut.stderr)
        # Two chunks where it says one, and one numbered past the count.
        for ordinal in (0, 1):
            doubled = export()
            doubled.append({**doubled[1], "chunk_id": "c-again", "ordinal": ordinal})
            self.assertIn("has 2 of its chunks here, of 1", run(doubled, pairs=PLAN).stderr)
        misnumbered = export()
        misnumbered[1]["ordinal"] = 1
        self.assertIn("has 1 of its chunks here, of 1", run(misnumbered, pairs=PLAN).stderr)
        # An event of an export says how many chunks it has.
        unsaid = export()
        del unsaid[0]["chunk_count"]
        done = run(unsaid, pairs=PLAN)
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("does not say how many chunks it has", done.stderr)
        for refused in (cut, done):
            self.assertNotIn("rent the hall", refused.stderr)

    def test_chunks_are_put_back_with_nothing_between_them(self):
        # A chunk may end inside a word. Put back as stored, the word is
        # whole and a search by it finds the statement.
        records = export()
        for record in records:
            if record.get("chunk_id") == "c-s12":
                record["text"] = "Street."
        first = next(i for i, r in enumerate(records) if r.get("chunk_id") == "c-s1")
        records[first - 1]["chunk_count"] = 2
        records[first]["text"] = "We will rent the hall on Elm Str"
        records.insert(first + 1, {**records[first], "chunk_id": "c-s1b", "ordinal": 1,
                                   "text": "eet for the spring concert."})
        rows = table(run(records, pairs=PLAN).stdout, "Looking back")
        self.assertEqual(rows[0][1], "1")

    def test_a_history_that_undoes_nothing_gives_no_count_of_it(self):
        plan = [{"id": "plan", "statements": ["s1", "s6", "s12"]}]
        self.assertNotIn("no longer stands", run(export(arrows=[("s12", "s1")]), pairs=plan).stdout)


class Journal(unittest.TestCase):
    """The working log: that it says what its header says it does."""

    @classmethod
    def setUpClass(cls):
        with open(JOURNAL, "rb") as f:
            cls.journal = tomllib.load(f)
        cls.ids = [said["id"] for sitting in cls.journal["sitting"] for said in sitting["said"]]
        cls.pos = {x: i for i, x in enumerate(cls.ids)}

    def test_statements_are_numbered_in_order(self):
        self.assertEqual(self.ids, [f"j{n:03d}" for n in range(1, len(self.ids) + 1)])
        days = [sitting["day"] for sitting in self.journal["sitting"]]
        self.assertEqual(days, sorted(set(days)))

    def test_every_history_lies_as_far_apart_as_it_says(self):
        seen = set()
        for h in self.journal["history"]:
            self.assertNotIn(h["id"], seen)
            seen.add(h["id"])
            at = [self.pos[x] for x in h["statements"]]
            self.assertEqual(at, sorted(at), h["id"])
            steps = [b - a for a, b in zip(at, at[1:])]
            self.assertTrue(steps, h["id"])
            if h["reach"] == "near":
                self.assertTrue(all(step <= 5 for step in steps), h["id"])
            elif h["reach"] == "mid":
                self.assertTrue(all(6 <= step <= 48 for step in steps), h["id"])
            else:
                self.assertEqual(h["reach"], "far", h["id"])
                # Further than a window of 48 grown by a third, and no
                # step in between: shown together sometimes proves little.
                self.assertGreater(max(steps), 64, h["id"])
                self.assertFalse([step for step in steps if 48 < step <= 64], h["id"])

    def test_what_a_history_undoes_is_an_earlier_statement_of_its_own(self):
        undone = stands = 0
        for h in self.journal["history"]:
            *earlier, _last = h["statements"]
            for x in h.get("undone", []) + h.get("stands", []):
                self.assertIn(x, earlier, h["id"])
            self.assertFalse(set(h.get("undone", [])) & set(h.get("stands", [])), h["id"])
            undone += len(h.get("undone", []))
            stands += len(h.get("stands", []))
        self.assertEqual((undone, stands), (7, 3))

    def test_controls_name_two_statements_of_different_histories(self):
        of = {x: h["id"] for h in self.journal["history"] for x in h["statements"]}
        for c in self.journal["control"]:
            self.assertLess(self.pos[c["a"]], self.pos[c["b"]], c["id"])
            self.assertFalse(c["a"] in of and of.get(c["a"]) == of.get(c["b"]), c["id"])

    def test_the_log_becomes_one_event_a_statement_in_seven_sessions(self):
        said, events = journal_events()
        self.assertEqual(said.strip(), f"{len(self.ids)} events")
        self.assertEqual([e["external_id"] for e in events], self.ids)
        times = [e["occurred_at"]["at"] for e in events]
        self.assertEqual(times, sorted(set(times)))
        self.assertEqual(len({e["structure"]["session"] for e in events}), len(self.journal["sitting"]))
        self.assertEqual({(e["actor"]["id"], e["actor"]["role"]) for e in events},
                         {("Maya", "user"), ("Kit", "assistant")})

    def test_the_log_is_scored_with_no_judge_at_all(self):
        # An export of the log as a store holds it before a judge reads it:
        # events and their text, and no arrows.
        _, events = journal_events()
        records = []
        for n, e in enumerate(events, 1):
            records.append({"record_kind": "event", "event_id": f"e{n}", "seq": n, "time_at": e["occurred_at"]["at"],
                            "chunk_count": 1, "key": {"scope": "log", "external_id": e["external_id"]}})
            records.append({"record_kind": "chunk", "chunk_id": f"c{n}", "event_id": f"e{n}", "ordinal": 0,
                            "text": e["content"]["text"]})
        done = run(records, journal=JOURNAL)
        self.assertEqual(done.returncode, 0, done.stderr)
        pairs = sum(len(h["statements"]) - 1 for h in self.journal["history"])
        self.assertIn(f"{len(events)} statements, 0 arrows between them. {pairs} pairs and "
                      f"{len(self.journal['control'])} controls; 0 name a statement", done.stdout)
        long = [h for h in self.journal["history"] if len(h["statements"]) > 2]
        self.assertEqual(len(long), 6)
        self.assertIn("was brought back, of 6. In brackets, the earlier statements brought back, of 12:", done.stdout)
        # What the README says search brings back of them.
        self.assertEqual(table(done.stdout, "### Whole histories")[2][1], "5 (11)")
        # With no judge the arrows bring back nothing, and no control is joined.
        self.assertEqual(table(done.stdout, "### Whole histories")[2][4], "0 (0)")
        self.assertIn(f"**Controls an arrow joins:** 0 of {len(self.journal['control'])}.", done.stdout)
        reach = {row[0]: row[1] for row in table(done.stdout, "By how far a history reaches")}
        self.assertEqual(reach, {r: str(sum(h["reach"] == r for h in long)) for r in {h["reach"] for h in long}})
        # And it knows of nothing that no longer stands.
        self.assertIn("- Undone, and the store says so: 0 of 7.", done.stdout)
        self.assertIn("- Still stands, and the store says otherwise: 0 of 3.", done.stdout)


if __name__ == "__main__":
    unittest.main()
