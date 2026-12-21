"""Ask the questions of questions.toml of a store that holds the journal.

    ask.py <questions.toml> <journal.toml> <core-memory> <core-memory.toml> [answers.json]

The store is one that ../trace/journal_to_events.py's events were ingested
into, and the config has a [matcher]. Each question is asked once, as
`core-memory select` asks it, and the answers are kept by the store: asked
again, they cost nothing. CORE_MEMORY_DATABASE_URL and the provider's key
are read by the command, not here.
"""

import json
import subprocess
import sys
import time
import tomllib


def select(command, config, sql):
    done = subprocess.run([command, "--config", config, "select", sql], capture_output=True, text=True)
    if done.returncode:
        sys.exit(f"core-memory select: {done.stderr.strip()}")
    return json.loads(done.stdout)


def judged(question, said):
    """What `said`, an answer by statement, got right and wrong of a question."""
    yes, either = set(question["yes"]), set(question.get("either", []))
    counted = {s: a for s, a in said.items() if s not in either}
    return {
        "expected": len(yes),
        "found": sorted(s for s, a in counted.items() if a == "yes" and s in yes),
        "missed": sorted(s for s in yes if counted.get(s) != "yes"),
        "wrong": sorted(s for s, a in counted.items() if a == "yes" and s not in yes),
        "unsure": sorted(s for s, a in counted.items() if a == "unsure"),
    }


def main(questions, journal, command, config, out=None):
    with open(journal, "rb") as f:
        texts = {s["text"]: s["id"] for sitting in tomllib.load(f)["sitting"] for s in sitting["said"]}
    with open(questions, "rb") as f:
        asked = tomllib.load(f)["question"]
    known = set(texts.values())
    kept, sums = [], {"calls": 0, "input_tokens": 0, "output_tokens": 0}
    found = missed = wrong = 0
    for q in asked:
        strange = (set(q["yes"]) | set(q.get("either", []))) - known
        if strange:
            sys.exit(f"{q['id']}: no such statements: {sorted(strange)}")
        ask = q["ask"].replace("'", "''")
        begun = time.monotonic()
        answer = select(command, config, f"SELECT text FROM statements WHERE sem_match(statement_id, '{ask}')")
        took = time.monotonic() - begun
        # What was not a yes and not a no. The question is answered from
        # what was said a moment ago.
        rest = select(command, config, f"SELECT text FROM statements WHERE sem_match(statement_id, '{ask}') IS NULL")
        said = {s: "no" for s in known}
        said.update({texts[row[0]]: "unsure" for row in rest["rows"]})
        said.update({texts[row[0]]: "yes" for row in answer["rows"]})
        tally = answer["matches"][0]
        result = judged(q, said)
        for name in sums:
            sums[name] += tally[name]
        found += len(result["found"])
        missed += len(result["missed"])
        wrong += len(result["wrong"])
        print(
            f"{q['id']:<18} {len(result['found'])} of {result['expected']} found, {len(result['wrong'])} wrong,"
            f" {len(result['unsure'])} unsure; {tally['calls']} calls,"
            f" {tally['input_tokens']} in, {tally['output_tokens']} out, {took:.1f} s"
        )
        for name in ("missed", "wrong", "unsure"):
            if result[name]:
                print(f"    {name}: {' '.join(result[name])}")
        kept.append({"question": q["id"], "tally": tally, "seconds": round(took, 2), **result})
    print(f"\nin all: {found} of {found + missed} found, {wrong} wrong, over {len(asked)} questions of {len(known)} statements")
    print(f"        {sums['calls']} calls, {sums['input_tokens']} tokens in, {sums['output_tokens']} out")
    if out:
        with open(out, "w", encoding="utf-8") as f:
            json.dump(kept, f, indent=1)


if __name__ == "__main__":
    if len(sys.argv) not in (5, 6):
        sys.exit(__doc__)
    main(*sys.argv[1:])
