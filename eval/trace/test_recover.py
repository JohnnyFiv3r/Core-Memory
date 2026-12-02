"""Checks for recover.py, on a synthetic export: no PostgreSQL, model or
network.

    python3 -I eval/trace/test_recover.py
"""

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

RECOVER = Path(__file__).resolve().parent / "recover.py"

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
    """Statements s1..s12 in time order, `arrows` between them, and for each
    of `groups` a group bead with an arrow to every member."""
    records = []
    for n in range(1, 13):
        name = f"s{n}"
        records.append(
            {"record_kind": "event", "event_id": f"e-{name}", "seq": n, "time_at": f"2024-01-{n:02d}T09:00:00Z",
             "key": {"scope": scope, "external_id": name}}
        )
        records.append(
            {"record_kind": "chunk", "chunk_id": f"c-{name}", "event_id": f"e-{name}", "ordinal": 0,
             "text": TEXT.get(name, f"Filler number {n} about gardening.")}
        )
    for a, b in arrows:
        records.append({"record_kind": "edge", "arrow": "repl", "from_bead": f"c-{a}", "to_bead": f"c-{b}"})
    for i, members in enumerate(groups):
        records.append({"record_kind": "bead", "bead_kind": "group", "bead_id": f"g-{i}"})
        for m in members:
            records.append({"record_kind": "edge", "arrow": "consists", "from_bead": f"g-{i}", "to_bead": f"c-{m}"})
    return records


def run(records, pairs=None, cases=None, hits=None, extra=()):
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
        return subprocess.run(args, capture_output=True, text=True, check=False)


def table(out, title):
    """The rows of the first table under `title`, as lists of cells."""
    rows = []
    for line in out.split(title, 1)[1].splitlines():
        if line.startswith("|") and not line.startswith("|---") and not line.startswith("| Statements"):
            rows.append([c.strip() for c in line.strip("|").split("|")])
        elif rows:
            break
    return rows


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
        self.assertIn("1 histories and 1 controls", out)

    def test_a_control_reached_through_a_third_statement_is_told_apart(self):
        pairs = PLAN + [{"id": "not-these", "earlier": "s2", "later": "s12", "kind": "control"}]
        out = run(export(arrows=[("s12", "s5"), ("s5", "s2")]), pairs=pairs).stdout
        self.assertIn("**Controls an arrow joins:** 0 of 1.", out)
        self.assertIn("**Controls the arrows reach within two steps:** 1 of 1: not-these.", out)

    def test_a_real_search_replaces_the_word_ranking(self):
        done = run(export(), pairs=PLAN, hits={"s12": ["s1"], "s1": ["s12"]})
        self.assertIn("Search: the ranking given with --hits.", done.stdout)
        self.assertEqual(table(done.stdout, "Looking back")[0], ["3", "1", "0", "1", "0", "1"])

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
        self.assertIn("1 histories and 1 controls", out)
        self.assertIn("- T#1: s1 and s12, 11 apart, arrows 1", out)

    def test_bands_split_by_how_far_apart(self):
        out = run(export(arrows=[("s12", "s1")]), pairs=PLAN, extra=["--bands", "5"]).stdout
        rows = table(out, "By how far apart")
        self.assertEqual(rows[0][:2], ["1 to 5", "0"])
        self.assertEqual(rows[1][:2], ["more than 5", "1"])

    def test_it_asks_for_one_source_of_pairs(self):
        done = run(export())
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("give --cases or --pairs", done.stderr)


if __name__ == "__main__":
    unittest.main()
