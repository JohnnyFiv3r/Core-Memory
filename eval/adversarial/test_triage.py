"""Checks for triage.py's report, on a synthetic export: no PostgreSQL, model
or network.

    python3 -I eval/adversarial/test_triage.py
"""

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

TRIAGE = Path(__file__).resolve().parent / "triage.py"

CASES = """
[[thread]]
id = "T1"
probe = "a short reply"

[[thread.message]]
id = "q"
speaker = "Ann"
at = 0
text = "Shall we renew the lease?"
triage = "keep"

[[thread.message]]
id = "hi"
speaker = "Bo"
at = 1
text = "Morning!"
triage = "aside"

[[thread.message]]
id = "yes"
speaker = "Bo"
at = 2
text = "Yes."
triage = "keep"

[[thread.message]]
id = "ok"
speaker = "Ann"
at = 3
text = "Good."

[[thread.pair]]
a = "yes"
b = "q"
not = ["none", "unsure"]
why = "One word decides it."

[[thread.pair]]
a = "hi"
b = "q"
expect = ["none"]
why = "A greeting."
"""

MESSAGES = ("q", "hi", "yes", "ok")


def export(scope="adversarial-1", verdicts=()):
    records = []
    for name in MESSAGES:
        records.append(
            {"record_kind": "event", "event_id": f"e-{name}", "key": {"scope": scope, "external_id": name}}
        )
        records.append(
            {"record_kind": "chunk", "chunk_id": f"c-{name}", "event_id": f"e-{name}", "ordinal": 0}
        )
    for later, earlier in verdicts:
        records.append(
            {"record_kind": "verdict", "later_bead": f"c-{later}", "earlier_bead": f"c-{earlier}"}
        )
    return records


def report(records, sorted_rows):
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        (tmp / "cases.toml").write_text(CASES, encoding="utf-8")
        (tmp / "export.jsonl").write_text("".join(json.dumps(r) + "\n" for r in records), encoding="utf-8")
        (tmp / "triage.jsonl").write_text("".join(json.dumps(r) + "\n" for r in sorted_rows), encoding="utf-8")
        done = subprocess.run(
            [sys.executable, "-I", str(TRIAGE), "report", tmp / "cases.toml", tmp / "export.jsonl", tmp / "triage.jsonl"],
            capture_output=True,
            text=True,
            check=False,
        )
    return done


def row(sorted_, passed_over):
    return {
        "workspace": "adversarial-1",
        "seq": 1,
        "model": "stand-in",
        "sorted": [f"c-{m}" for m in sorted_],
        "passed_over": [f"c-{m}" for m in passed_over],
    }


class Report(unittest.TestCase):
    def test_a_greeting_passed_over_costs_nothing(self):
        done = report(export(), [row(("hi", "yes", "ok"), ("hi",))])
        self.assertEqual(done.returncode, 0, done.stderr)
        out = done.stdout
        self.assertIn("3 of 4 thread messages were sorted, in 1 calls: 1 passed over, 2 kept. 1 were not sorted", out)
        self.assertIn("| keep | 2 | 1 | 0 | 1 |", out)
        self.assertIn("| aside | 1 | 0 | 1 | 0 |", out)
        self.assertIn("| neither | 1 | 1 | 0 | 0 |", out)
        self.assertIn("**Marked keep, and passed over:** none.", out)
        # The greeting's pair expects no relationship, so nothing is lost.
        self.assertIn("whose later message was passed over:** none.", out)
        self.assertIn("- hi [Bo] Morning! *(marked aside)*", out)

    def test_a_short_reply_passed_over_is_named_with_the_pair_it_loses(self):
        done = report(export(), [row(MESSAGES, ("yes", "ok"))])
        self.assertEqual(done.returncode, 0, done.stderr)
        out = done.stdout
        self.assertIn("**Marked keep, and passed over:** \n- yes [Bo] Yes.", out)
        self.assertIn("- yes with q: no verdict. yes: Yes.", out)

    def test_a_pair_judged_from_the_other_side_is_said_to_have_a_verdict(self):
        done = report(export(verdicts=[("yes", "q")]), [row(MESSAGES, ("yes",))])
        self.assertIn("- yes with q: the judge gave a verdict all the same.", done.stdout)

    def test_no_recorded_call_is_said(self):
        done = report(export(), [])
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn("No triage call was recorded", done.stdout)


if __name__ == "__main__":
    unittest.main()
