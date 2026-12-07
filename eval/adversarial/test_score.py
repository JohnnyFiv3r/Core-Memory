"""Checks for score.py, on synthetic exports: no PostgreSQL, model or network.

    python3 -I eval/adversarial/test_score.py

Each test runs score.py as a command, as run.sh and people do. The files in
testdata/ are what score.py printed for the same exports before it refused
a message stored as more than one chunk.
"""

import json
import subprocess
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
SCORE = HERE / "score.py"
TESTDATA = HERE / "testdata"

CASES = """
[[read]]
id = "R1"
probe = "decisions"
text = "We will ship on Friday."
expect = ["decision"]
why = "It settles the date."

[[thread]]
id = "T1"
probe = "a budget that changes"

[[thread.message]]
id = "a"
speaker = "Ann"
text = "Alice sets the budget at ten thousand."
expect = ["decision"]

[[thread.message]]
id = "b"
speaker = "Bo"
text = "Alicia raises the budget to twelve thousand."

[[thread.message]]
id = "c"
speaker = "Cy"
text = "The budget is approved."

[[thread.pair]]
a = "a"
b = "b"
expect = ["cause"]

[[thread.pair]]
a = "b"
b = "c"
expect = ["repl"]
why = "The raise replaces the first figure."

[[thread.names]]
same = ["Alice", "Alicia"]

[[thread.no_name]]
name = "budget"
"""

THREAD = """
[[thread]]
id = "{id}"
probe = "a thread of its own"

[[thread.message]]
id = "{message}"
speaker = "Ann"
text = "SECRET-TEXT-{message}"
"""


def event(scope, name):
    return {
        "record_kind": "event",
        "event_id": f"{scope}:e{name}",
        "key": {"scope": scope, "external_id": name},
    }


def chunk(scope, name, ordinal, text):
    return {
        "record_kind": "chunk",
        "chunk_id": f"{scope}:{name}{ordinal + 1}",
        "event_id": f"{scope}:e{name}",
        "ordinal": ordinal,
        "text": text,
    }


def typed(scope, name, key):
    return {
        "record_kind": "chunk_read",
        "chunk_id": f"{scope}:{name}1",
        "status": "typed",
        "type": {"key": key},
    }


def verdict(scope, earlier, later, said, arrow, direction, read_no=1):
    return {
        "record_kind": "verdict",
        "earlier_bead": f"{scope}:{earlier}",
        "later_bead": f"{scope}:{later}",
        "read_no": read_no,
        "verdict": said,
        "arrow": arrow,
        "direction": direction,
    }


def run(scope, a_chunks=1, verdict_from="a1", fuller=False, said="cause", r1="decision"):
    """One run of CASES: message a stored as `a_chunks` chunks, and the judge's
    first-read verdict on `verdict_from` to b's chunk. With `fuller`, also
    what fills the other sections of the report."""
    texts = {
        "a": "Alice sets the budget at ten thousand.",
        "b": "Alicia raises the budget to twelve thousand.",
        "c": "The budget is approved.",
        "R1": "We will ship on Friday.",
    }
    records = [event(scope, name) for name in texts]
    for name, text in texts.items():
        records.append(chunk(scope, name, 0, text))
    for ordinal in range(1, a_chunks):
        records.append(chunk(scope, "a", ordinal, "and then some more of it."))
    records.append(typed(scope, "R1", r1))
    records.append(typed(scope, "a", "decision"))
    records.append(verdict(scope, verdict_from, "b1", "leadsto", said, "earlier_to_later"))
    if fuller:
        records += [
            # Said of a pair no case names.
            verdict(scope, "a1", "c1", "leadsto", "enables", "earlier_to_later"),
            # A wrong answer, so that the pair's why is printed.
            verdict(scope, "b1", "c1", "none", None, None),
            # A second read of a named pair.
            verdict(scope, "a1", "b1", "leadsto", said, "earlier_to_later", read_no=2),
            {
                "record_kind": "edge",
                "from_bead": f"{scope}:b1",
                "to_bead": f"{scope}:c1",
                "arrow": "repl",
            },
            {
                "record_kind": "name_link",
                "a_bead": f"{scope}:a1",
                "a_start": 0,
                "a_end": 5,
                "b_bead": f"{scope}:b1",
                "b_start": 0,
                "b_end": 6,
            },
            {"record_kind": "bead", "bead_id": f"{scope}:g", "bead_kind": "group"},
            {
                "record_kind": "edge",
                "from_bead": f"{scope}:g",
                "to_bead": f"{scope}:a1",
                "arrow": "same-memory",
            },
        ]
    return records


def score(records, cases=CASES, flags=()):
    """What score.py returns, prints and complains of for an export."""
    with tempfile.TemporaryDirectory() as folder:
        folder = Path(folder)
        (folder / "cases.toml").write_text(cases, encoding="utf-8")
        (folder / "export.jsonl").write_text(
            "".join(json.dumps(r) + "\n" for r in records), encoding="utf-8"
        )
        done = subprocess.run(
            [sys.executable, "-I", str(SCORE), *flags, str(folder / "cases.toml"), str(folder / "export.jsonl")],
            capture_output=True,
            text=True,
            encoding="utf-8",
        )
    return done.returncode, done.stdout, done.stderr


def golden(name):
    return (TESTDATA / name).read_text(encoding="utf-8")


class OneChunkExportsScoreAsTheyAlwaysDid(unittest.TestCase):
    def test_a_one_chunk_export_prints_what_it_printed_before(self):
        code, out, err = score(run("adversarial-1"))
        self.assertEqual((code, err), (0, ""))
        self.assertIn("- a → b: right. Said cause; right: cause", out)
        self.assertEqual(out, golden("one_chunk.md"))

    def test_every_section_of_a_one_run_report_is_unchanged(self):
        code, out, err = score(run("adversarial-1", fuller=True))
        self.assertEqual((code, err), (0, ""))
        for section in ("written after a check", "also said, unscored", "linked", "linked to nothing"):
            self.assertIn(section, out)
        self.assertEqual(out, golden("one_run.md"))

    def test_every_section_of_a_several_runs_report_is_unchanged(self):
        records = run("adversarial-1", fuller=True) + run("adversarial-2", fuller=True, said="result", r1="outcome")
        code, out, err = score(records)
        self.assertEqual((code, err), (0, ""))
        for section in ("pair by pair", "Group beads", "cases not right in every run"):
            self.assertIn(section, out)
        self.assertEqual(out, golden("two_runs.md"))


class TwoMemoriesMayHoldSeveralArrows(unittest.TestCase):
    def said_also(self, arrow, kind, cases=CASES):
        records = run("adversarial-1")
        records.append(verdict("adversarial-1", "a1", "b1", kind, arrow, "later_to_earlier"))
        return score(records, cases)

    def test_one_of_the_arrows_is_the_answer_and_each_is_shown(self):
        code, out, err = self.said_also("source", "express")
        self.assertEqual((code, err), (0, ""))
        self.assertIn("- a → b: right. Said cause + source-of; right: cause", out)

    def test_an_arrow_the_case_rules_out_is_wrong_beside_the_right_one(self):
        ruled_out = CASES.replace(
            'a = "a"\nb = "b"\nexpect = ["cause"]',
            'a = "a"\nb = "b"\nexpect = ["cause"]\nnot = ["implem", "implorg"]',
        )
        self.assertNotEqual(ruled_out, CASES)
        code, out, err = self.said_also("implem", "leadsto", ruled_out)
        self.assertEqual((code, err), (0, ""))
        self.assertIn("- a → b: **wrong**. Said cause + implorg; right: cause; anything but implem, implorg", out)
        code, out, err = self.said_also("source", "express", ruled_out)
        self.assertIn("- a → b: right. Said cause + source-of; right: cause; anything but implem, implorg", out)


# The arrows by which one memory ends another, from the ending one's side.
ENDING = ("repl", "withdraws")


class AnEndingIsRightOnlyFromTheLaterMessage(unittest.TestCase):
    """On the cases as they are checked in: wherever a case wants a memory
    ended, a judge that ends the other one of the two is wrong."""

    def report(self, arrow, direction):
        """score.py's lines for every pair of cases.toml that expects an
        ending, when the judge gave each of them `arrow` in `direction`."""
        text = (HERE / "cases.toml").read_text(encoding="utf-8")
        records, wanted = [], []
        for thread in tomllib.loads(text)["thread"]:
            at = {m["id"]: m.get("at", 0) for m in thread["message"]}
            for name, m in ((m["id"], m) for m in thread["message"]):
                records += [event("run", name), chunk("run", name, 0, m["text"])]
            for pair in thread.get("pair", []):
                if not set(pair.get("expect", [])) & {"ends", "repl", "repl-by", "withdraws", "withdrawn-by"}:
                    continue
                a, b = pair["a"], pair["b"]
                self.assertGreater(at[a], at[b], f"{a} is the later message")
                records.append(verdict("run", f"{b}1", f"{a}1", "leadsto", arrow, direction))
                wanted.append(f"- {a} → {b}: ")
        code, out, err = score(records, text)
        self.assertEqual((code, err), (0, ""))
        found = {w: [line for line in out.splitlines() if line.startswith(w)] for w in wanted}
        self.assertTrue(found)
        return found

    def test_the_later_message_ending_the_earlier_is_right(self):
        wrong = [lines for lines in self.report("repl", "later_to_earlier").values() if ": right." not in lines[0]]
        self.assertEqual(wrong, [])

    def test_the_earlier_message_ending_the_later_is_wrong(self):
        for arrow in ENDING:
            found = self.report(arrow, "earlier_to_later")
            accepted = [lines[0] for lines in found.values() if ": **wrong**." not in lines[0]]
            self.assertEqual(accepted, [], arrow)


class SeveralRunsSayWhichMemoryAWrittenArrowEnded(unittest.TestCase):
    def written(self, source, target):
        edge = {"record_kind": "edge", "arrow": "repl"}
        records = []
        for scope in ("adversarial-1", "adversarial-2"):
            records += run(scope)
            records.append(dict(edge, from_bead=f"{scope}:{source}", to_bead=f"{scope}:{target}"))
        code, out, err = score(records)
        self.assertEqual((code, err), (0, ""))
        return next(line for line in out.splitlines() if line.startswith("- T1 b → c "))

    def test_the_written_arrow_is_named_from_the_pairs_first_message(self):
        self.assertIn("no verdict → repl; no verdict → repl.", self.written("b1", "c1"))
        self.assertIn("no verdict → repl-by; no verdict → repl-by.", self.written("c1", "b1"))


HEADER = (
    "score.py: cannot score this export: a case message was stored as more than one chunk. "
    "The judge's verdict on a pair is scored on each message's first chunk only, so a verdict on a "
    'later chunk would be reported as "no verdict". Every case message must fit in one chunk '
    "(4096 bytes under run.sh's profile); shorten the message, or score an export where it does. "
    "(--reader-only is not refused.)"
)


def split_threads(count, chunks=2, name="m"):
    """`count` extra threads of one message each, stored as `chunks` chunks,
    and the cases and records for them."""
    cases, records = CASES, run("adversarial-1")
    for i in range(count):
        message = f"{name}{i:02}"
        cases += THREAD.format(id=f"X{i:02}", message=message)
        records.append(event("adversarial-1", message))
        for ordinal in range(chunks):
            records.append(chunk("adversarial-1", message, ordinal, f"SECRET-TEXT-{message}"))
    return cases, records


class ACaseMessageStoredAsSeveralChunksIsRefused(unittest.TestCase):
    def refused(self, records, cases=CASES, flags=()):
        code, out, err = score(records, cases, flags)
        self.assertEqual((code, out), (1, ""))
        self.assertTrue(err.startswith(HEADER + "\n"), err)
        return err.splitlines()[1:]

    def test_a_verdict_on_a_later_chunk_is_refused_not_scored_as_no_verdict(self):
        details = self.refused(run("adversarial-1", a_chunks=2, verdict_from="a2"))
        self.assertEqual(details, ["  thread T1, message a: 2 chunks"])

    def test_a_split_message_is_refused_wherever_the_verdict_is(self):
        details = self.refused(run("adversarial-1", a_chunks=2, verdict_from="a1"))
        self.assertEqual(details, ["  thread T1, message a: 2 chunks"])

    def test_a_split_message_in_a_thread_with_no_pair_is_refused(self):
        cases, records = split_threads(1)
        self.assertEqual(self.refused(records, cases), ["  thread X00, message m00: 2 chunks"])

    def test_a_split_read_case_is_named_as_a_read_case(self):
        records = run("adversarial-1") + [chunk("adversarial-1", "R1", 1, "more")]
        self.assertEqual(self.refused(records), ["  read case R1: 2 chunks"])

    def test_the_refusal_lists_ten_and_counts_the_rest(self):
        cases, records = split_threads(11)
        details = self.refused(records, cases)
        self.assertEqual(len(details), 11)
        self.assertEqual(details[0], "  thread X00, message m00: 2 chunks")
        self.assertEqual(details[9], "  thread X09, message m09: 2 chunks")
        self.assertEqual(details[10], "  ... and 1 more")

    def test_ten_split_messages_are_all_listed_and_nothing_is_counted_after(self):
        cases, records = split_threads(10)
        details = self.refused(records, cases)
        self.assertEqual(len(details), 10)
        self.assertNotIn("more", "".join(details))

    def test_a_check_is_reported_by_what_it_answered(self):
        """From rubric revision 8 a second read is a check: its verdict says
        whether a memory still stands, and `none` says that it does."""
        judge = {"judge": {"rubric_rev": 8}}
        records = run("adversarial-1")
        held = lambda earlier, later, arrow, said: dict(
            verdict("adversarial-1", earlier, later, said, arrow, "later_to_earlier" if said == "leadsto" else "undirected"),
            note="awaits_second_read", **judge)
        again = lambda earlier, later, arrow, said: dict(
            verdict("adversarial-1", earlier, later, said, arrow,
                    "later_to_earlier" if said == "leadsto" else "undirected", read_no=2), **judge)
        records += [
            # A replacement the check gave again, and which was written.
            held("b1", "c1", "repl", "leadsto"),
            again("b1", "c1", "repl", "leadsto"),
            {"record_kind": "edge", "from_bead": "adversarial-1:c1", "to_bead": "adversarial-1:b1", "arrow": "repl"},
            # A contradiction to which the check said the memory stands.
            held("a1", "c1", "!contradicts", "near"),
            again("a1", "c1", None, "none"),
            # A memory no arrow was held of, which the check would have ended.
            again("a1", "R11", "withdraws", "leadsto"),
        ]
        code, out, err = score(records)
        self.assertEqual((code, err), (0, ""))
        self.assertIn("## The checks", out)
        self.assertIn("| adversarial-1 | 2 | 1 | 1 | 1 | 1 |", out)
        self.assertIn("- adversarial-1: c and a: first read `!contradicts`, check stands", out)
        self.assertIn("- adversarial-1: R1 and a: no arrow was held, check withdrawn", out)
        self.assertIn("- b → c: right. Said repl-by; check: replaced; right: repl", out.replace("**wrong**", "right"))
        self.assertIn("- written after a check: c repl b", out)

    def test_an_export_from_before_checks_has_no_checks_to_report(self):
        code, out, err = score(run("adversarial-1", fuller=True))
        self.assertEqual((code, err), (0, ""))
        self.assertNotIn("## The checks", out)
        self.assertIn("second read: cause", out)

    def test_the_refusal_holds_no_message_text(self):
        cases, records = split_threads(1)
        self.refused(records, cases)
        _, _, err = score(records, cases)
        self.assertNotIn("SECRET-TEXT", err)
        self.assertNotIn("Alice", err)

    def test_a_long_message_id_is_cut(self):
        cases, records = split_threads(1, name="m" * 80)
        details = self.refused(records, cases)
        self.assertEqual(details, [f"  thread X00, message {'m' * 60}: 2 chunks"])

    def test_a_line_break_in_an_id_never_starts_a_line_of_its_own(self):
        cases, records = split_threads(11)
        cases = cases.replace('id = "X00"', 'id = "X00\\nextra line"', 1)
        code, out, err = score(records, cases)
        self.assertEqual((code, out), (1, ""))
        lines = err.splitlines()
        self.assertLessEqual(len(lines), 12)
        self.assertFalse([line for line in lines if line.startswith("extra line")], err)
        self.assertEqual(lines[1], "  thread X00\\nextra line, message m00: 2 chunks")

    def test_other_control_characters_in_an_id_are_escaped(self):
        cases, records = split_threads(1)
        cases = cases.replace('id = "X00"', 'id = "X\\t\\u2028Y"', 1)
        code, out, err = score(records, cases)
        self.assertEqual((code, out), (1, ""))
        lines = err.splitlines()
        self.assertEqual(len(lines), 2, err)
        self.assertEqual(lines[1], "  thread X\\t\\u2028Y, message m00: 2 chunks")

    def test_a_message_split_in_one_run_of_several_is_listed_once_with_the_largest_count(self):
        records = run("adversarial-1", a_chunks=2) + run("adversarial-2", a_chunks=3)
        self.assertEqual(self.refused(records), ["  thread T1, message a: 3 chunks"])

    def test_a_message_that_was_not_stored_is_not_refused(self):
        records = [r for r in run("adversarial-1") if r.get("chunk_id") != "adversarial-1:c1"]
        code, out, err = score(records)
        self.assertEqual((code, err), (0, ""))
        self.assertIn("c Cy", out)

    def test_reader_only_scores_a_split_message(self):
        code, out, err = score(run("adversarial-1", a_chunks=2, verdict_from="a2"), flags=("--reader-only",))
        self.assertEqual((code, err), (0, ""))
        self.assertTrue(out.startswith("# Adversarial cases"))

    def test_an_empty_export_still_says_it_holds_no_events(self):
        code, out, err = score([])
        self.assertEqual((code, out, err.strip()), (1, "", "score.py: the export holds no events"))


if __name__ == "__main__":
    unittest.main()
