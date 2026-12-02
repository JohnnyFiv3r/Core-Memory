"""What a triage before the judge did with the cases' messages, for a
person to read. run.sh runs it when TRIAGE_MODEL is set.

    triage.py dump <triage.jsonl>
    triage.py report <cases.toml> <export.jsonl> <triage.jsonl>

`dump` copies what the engine recorded of each triage call out of the
run's database (CORE_MEMORY_DATABASE_URL), with psql: the IDs of the
memories the call sorted and of those it passed over, and no text. An
export does not carry them yet. psql is given the address in its
environment, never on its command line.

`report` says, for each run in the export, how many of the threads'
messages were sorted and how many were passed over, what became of the
messages a case marks `triage = "keep"` or `"aside"`, which scored pairs
lost their later message, and every message passed over, in its words. A
message that was not sorted went to the judge as it would without a
triage. It scores nothing: score.py counts a pair the judge was never
shown as having no verdict, which is what passing a message over costs.
"""

import collections
import json
import os
import re
import subprocess
import sys
import tomllib
import urllib.parse

TEXT = 160
SQL = (
    "SELECT json_build_object('workspace', workspace_id, 'seq', seq, 'model', model, "
    "'sorted', sorted_beads, 'passed_over', passed_over) "
    "FROM core_memory.triage_reads ORDER BY workspace_id, seq"
)
# What an address may say after its `?`, and the variable psql reads it from.
SETTINGS = {"sslmode": "PGSSLMODE", "sslrootcert": "PGSSLROOTCERT", "options": "PGOPTIONS"}
# An answer that says two memories are not related.
UNRELATED = {"none", "unsure"}


def lines(path):
    with open(path, encoding="utf-8") as f:
        for line in f:
            try:
                value = json.loads(line)
            except json.JSONDecodeError:
                continue
            if isinstance(value, dict):
                yield value


def short(text):
    text = " ".join(text.split())
    return text if len(text) <= TEXT else text[:TEXT] + "…"


def dump(out):
    url = os.environ.get("CORE_MEMORY_DATABASE_URL")
    if not url:
        sys.exit("triage.py: CORE_MEMORY_DATABASE_URL is not set")
    parts = urllib.parse.urlsplit(url)
    if parts.scheme not in ("postgres", "postgresql"):
        sys.exit("triage.py: CORE_MEMORY_DATABASE_URL is not a postgresql:// address")
    env = dict(os.environ)
    for name, value in (
        ("PGHOST", parts.hostname),
        ("PGPORT", parts.port),
        ("PGUSER", parts.username),
        ("PGPASSWORD", parts.password),
        ("PGDATABASE", parts.path.lstrip("/")),
    ):
        if value:
            env[name] = urllib.parse.unquote(str(value))
    for key, value in urllib.parse.parse_qsl(parts.query):
        if key not in SETTINGS:
            sys.exit(f"triage.py: cannot give psql the address's `{key}` setting")
        env[SETTINGS[key]] = value
    try:
        done = subprocess.run(
            ["psql", "-X", "-A", "-t", "-q", "-v", "ON_ERROR_STOP=1", "-c", SQL],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
    except FileNotFoundError:
        sys.exit("triage.py: psql is not installed, so what the triage passed over cannot be listed")
    if done.returncode != 0:
        sys.exit(f"triage.py: psql could not read core_memory.triage_reads: {done.stderr.strip()}")
    with open(out, "w", encoding="utf-8") as f:
        f.write(done.stdout)


def related(pair):
    """Whether a case expects the pair's two messages to be related."""
    if "expect" in pair:
        return any(answer not in UNRELATED for answer in pair["expect"])
    return "none" in pair.get("not", [])


def report(cases_path, export, triage):
    with open(cases_path, "rb") as f:
        cases = tomllib.load(f)
    threads = cases.get("thread", [])
    order = {m["id"]: i for i, m in enumerate(m for t in threads for m in t["message"])}
    message = {m["id"]: m for t in threads for m in t["message"]}

    events, first_chunk = {}, {}
    records = list(lines(export))
    for r in records:
        if r["record_kind"] == "event":
            events[r["event_id"]] = (r["key"]["scope"], r["key"]["external_id"])
    for r in sorted((r for r in records if r["record_kind"] == "chunk"), key=lambda c: c["ordinal"]):
        first_chunk.setdefault(r["event_id"], r["chunk_id"])
    # A message's bead is its first chunk.
    bead_of = collections.defaultdict(dict)
    for event, (scope, external) in events.items():
        if external in message and event in first_chunk:
            bead_of[scope][external] = first_chunk[event]
    verdicts = collections.Counter(
        frozenset((r["earlier_bead"], r["later_bead"])) for r in records if r["record_kind"] == "verdict"
    )

    calls = collections.Counter()
    sorted_, passed = set(), set()
    models = set()
    for row in lines(triage):
        calls[row["workspace"]] += 1
        models.add(row["model"])
        sorted_.update(row["sorted"])
        passed.update(row["passed_over"])

    key = lambda s: [int(p) if p.isdigit() else p for p in re.split(r"(\d+)", s)]
    w = ["# Triage\n"]
    if not calls:
        w.append("No triage call was recorded: every message went to the judge unsorted.")
        print("\n".join(w))
        return
    w.append(f"Sorted by {', '.join(sorted(models))}.\n")
    for scope in sorted(bead_of, key=key):
        beads = bead_of[scope]
        was = {}
        for mid, bead in beads.items():
            was[mid] = "passed over" if bead in passed else "kept" if bead in sorted_ else "not sorted"
        count = collections.Counter(was.values())
        # A run's workspace has its scope's name (run.sh).
        w.append(f"## {scope}\n")
        w.append(
            f"{count['kept'] + count['passed over']} of {len(was)} thread messages were sorted, in "
            f"{calls.get(scope, 0)} calls: {count['passed over']} passed over, {count['kept']} kept. "
            f"{count['not sorted']} were not sorted and went to the judge as they were.\n"
        )
        w.append("| A case marks it | Messages | Kept | Passed over | Not sorted |")
        w.append("|---|---|---|---|---|")
        for mark in ("keep", "aside", None):
            mine = [mid for mid in was if message[mid].get("triage") == mark]
            c = collections.Counter(was[mid] for mid in mine)
            w.append(
                f"| {mark or 'neither'} | {len(mine)} | {c['kept']} | {c['passed over']} | {c['not sorted']} |"
            )
        w.append("")

        wrong = [mid for mid in was if message[mid].get("triage") == "keep" and was[mid] == "passed over"]
        w.append("**Marked keep, and passed over:** " + ("none." if not wrong else ""))
        for mid in sorted(wrong, key=order.get):
            w.append(f"- {mid} [{message[mid]['speaker']}] {short(message[mid]['text'])}")
        w.append("")

        lost = []
        for thread in threads:
            for pair in thread.get("pair", []):
                if not related(pair) or pair["a"] not in was or pair["b"] not in was:
                    continue
                later, earlier = sorted((pair["a"], pair["b"]), key=order.get, reverse=True)
                if was[later] != "passed over":
                    continue
                seen = verdicts[frozenset((beads[later], beads[earlier]))]
                lost.append(
                    f"- {later} with {earlier}: "
                    + ("the judge gave a verdict all the same" if seen else "no verdict")
                    + f". {later}: {short(message[later]['text'])}"
                )
        w.append(
            "**Scored pairs a case expects to be related, whose later message was passed over:** "
            + ("none." if not lost else "")
        )
        w.extend(lost)
        w.append("")

        w.append("**Every message passed over:**\n")
        for mid in sorted((m for m in was if was[m] == "passed over"), key=order.get):
            mark = message[mid].get("triage")
            w.append(
                f"- {mid} [{message[mid]['speaker']}] {short(message[mid]['text'])}"
                + (f" *(marked {mark})*" if mark else "")
            )
        w.append("")
    print("\n".join(w))


if __name__ == "__main__":
    args = sys.argv[1:]
    if len(args) == 2 and args[0] == "dump":
        dump(args[1])
    elif len(args) == 4 and args[0] == "report":
        report(*args[1:])
    else:
        sys.exit(__doc__)
