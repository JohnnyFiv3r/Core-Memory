"""Ask the questions of questions.toml, or of words.toml, of a store that
holds the journal.

    ask.py <questions> <journal.toml> <core-memory> <core-memory.toml> [answers.json]

The store is one that ../trace/journal_to_events.py's events were ingested
into, and the config has a [matcher]. Each question is asked once, as
`core-memory select` asks it, with sem_match where it says which statements
to say yes of and with sem_extract where it says which words answer it, and the answers are kept by the store: asked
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


def quoted(question, said):
    """What `said`, the words by statement, got right and wrong of a question."""
    gives, either = question["gives"], set(question.get("either", []))
    given = {s: words for s, words in said.items() if s not in either}
    right = {s for s, a in gives.items() if given.get(s) and a["core"] in given[s] and given[s] in a["within"]}
    return {
        "expected": len(gives),
        "found": sorted(right),
        "missed": sorted(s for s in gives if not given.get(s)),
        # Of a statement that gives one, words too many, too few or others.
        "cut_otherwise": {s: given[s] for s in sorted(gives) if given.get(s) and s not in right},
        "wrong": {s: words for s, words in sorted(given.items()) if words and s not in gives},
    }


def ask_yes_or_no(command, config, q, texts):
    ask = q["ask"].replace("'", "''")
    answer = select(command, config, f"SELECT text FROM statements WHERE sem_match(statement_id, '{ask}')")
    # What was not a yes and not a no. The question is answered from what
    # was said a moment ago.
    rest = select(command, config, f"SELECT text FROM statements WHERE sem_match(statement_id, '{ask}') IS NULL")
    said = {s: "no" for s in texts.values()}
    said.update({texts[row[0]]: "unsure" for row in rest["rows"]})
    said.update({texts[row[0]]: "yes" for row in answer["rows"]})
    return judged(q, said), answer["matches"][0]


def ask_for_words(command, config, q, texts):
    ask = q["ask"].replace("'", "''")
    answer = select(command, config, f"SELECT text, sem_extract(statement_id, '{ask}') FROM statements")
    return quoted(q, {texts[text]: words for text, words in answer["rows"]}), answer["extracts"][0]


def check(q, texts):
    """Exits where a statement a question names, or its words, are not there."""
    by_id = {s: text for text, s in texts.items()}
    gives = q.get("gives", {})
    names = set(gives) | set(q.get("yes", [])) | set(q.get("either", []))
    strange = sorted(names - set(by_id))
    strange += sorted(s for s, a in gives.items() if s in by_id and not (a["core"] in a["within"] in by_id[s]))
    if strange:
        sys.exit(f"{q['id']}: not in the journal: {strange}")


def main(questions, journal, command, config, out=None):
    with open(journal, "rb") as f:
        texts = {s["text"]: s["id"] for sitting in tomllib.load(f)["sitting"] for s in sitting["said"]}
    with open(questions, "rb") as f:
        asked = tomllib.load(f)["question"]
    for q in asked:
        check(q, texts)
    kept, sums = [], {"calls": 0, "input_tokens": 0, "output_tokens": 0}
    found = expected = wrong = 0
    for q in asked:
        begun = time.monotonic()
        result, tally = (ask_for_words if "gives" in q else ask_yes_or_no)(command, config, q, texts)
        took = time.monotonic() - begun
        for name in sums:
            sums[name] += tally[name]
        found += len(result["found"])
        expected += result["expected"]
        wrong += len(result["wrong"])
        unread = sum(group["statements"] for group in tally.get("unread", []))
        others = "".join(f", {len(result[name])} {called}" for name, called in OTHERS.items() if name in result)
        print(
            f"{q['id']:<18} {len(result['found'])} of {result['expected']} found, {len(result['wrong'])} wrong{others},"
            f" {unread} not read; {tally['calls']} calls,"
            f" {tally['input_tokens']} in, {tally['output_tokens']} out, {took:.1f} s"
        )
        for name in ("missed", "wrong", *OTHERS):
            what = result.get(name)
            if isinstance(what, dict):
                for statement, words in what.items():
                    print(f"    {name}: {statement} {words!r}")
            elif what:
                print(f"    {name}: {' '.join(what)}")
        kept.append({"question": q["id"], "tally": tally, "seconds": round(took, 2), **result})
    print(f"\nin all: {found} of {expected} found, {wrong} wrong, over {len(asked)} questions of {len(texts)} statements")
    print(f"        {sums['calls']} calls, {sums['input_tokens']} tokens in, {sums['output_tokens']} out")
    if out:
        with open(out, "w", encoding="utf-8") as f:
            json.dump(kept, f, indent=1, ensure_ascii=False)


# What else an answer can be, for each kind of question.
OTHERS = {"unsure": "unsure", "cut_otherwise": "cut otherwise"}


if __name__ == "__main__":
    if len(sys.argv) not in (5, 6):
        sys.exit(__doc__)
    main(*sys.argv[1:])
