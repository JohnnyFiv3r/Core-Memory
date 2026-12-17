"""Checks for report.py's cost table, on synthetic rounds: no PostgreSQL,
model or network.

    python3 -I eval/locomo-smoke/test_report.py

Each test runs report.py as a command, as run.sh and people do.
"""

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPORT = Path(__file__).resolve().parent / "report.py"


def read(input_tokens, output_tokens, cache_read, cache_write):
    return {
        "read": {
            "calls": 1,
            "stored": 1,
            "input_tokens": input_tokens,
            "output_tokens": output_tokens,
            "cache_read_tokens": cache_read,
            "cache_write_tokens": cache_write,
            "problem": None,
        }
    }


def cached_cell(rounds):
    """The `read / written` cell of the one binding's row."""
    with tempfile.TemporaryDirectory() as out:
        out = Path(out)
        (out / "check.jsonl").write_text(
            '{"reader":{"binding":"local"}}\n{"binding":"local","model":"stand-in-1"}\n'
        )
        (out / "rounds.jsonl").write_text("".join(json.dumps(r) + "\n" for r in rounds))
        text = subprocess.run(
            [sys.executable, "-I", str(REPORT), str(out)],
            check=True,
            capture_output=True,
            text=True,
        ).stdout
    row = next(line for line in text.splitlines() if line.startswith("| local |"))
    return row.split("|")[6].strip()


class CacheCells(unittest.TestCase):
    def test_a_count_the_provider_gave_is_shown_as_it_is(self):
        self.assertEqual(cached_cell([read(500, 10, 450, 0)]), "450 / 0")

    def test_no_count_from_a_reply_is_unknown(self):
        self.assertEqual(cached_cell([read(500, 10, None, None)]), "? / ?")

    def test_a_reply_that_left_out_its_input_count_too_is_still_unknown(self):
        self.assertEqual(cached_cell([read(0, 60, None, None)]), "? / ?")

    def test_a_later_round_that_gave_counts_does_not_hide_that_one_did_not(self):
        rounds = [read(0, 60, None, None), read(500, 10, 450, 0)]
        self.assertEqual(cached_cell(rounds), "450? / 0?")

    def test_a_round_with_no_reply_leaves_nothing_out(self):
        self.assertEqual(cached_cell([read(0, 0, None, None)]), "0 / 0")


if __name__ == "__main__":
    unittest.main()
