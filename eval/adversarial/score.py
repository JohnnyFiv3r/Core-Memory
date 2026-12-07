"""Scores what the engine stored against the answers in cases.toml, for a
person to read.

    score.py [--reader-only] <cases.toml> <export.jsonl>

The reader is scored on each message's type. The judge is scored on what
its first read said of each pair the cases name. An arrow that changes what
is current, and a contradiction, is written only when a check gives it
again: the report says which were, and lists what every check answered. It may give two memories
more than one arrow, and each is a verdict of its own: a pair is right if
one of them is among the answers the case expects, and none is among those
it rules out. A pair with no verdict, because the judge was never shown it
or every reply about it was rejected, is counted apart, never as a no. A case message stored as more
than one chunk is refused, not scored, unless --reader-only.

Each scope in the export is one run of the cases (run.sh puts each repeat
in a scope and workspace of its own). With one run the report goes case by
case, with everything else the judge related within a thread listed,
unscored, to be read. With several it says, for each pair and each case,
how many runs got it right and what each run said: one run is a sample of
one, and the judge answers a hard pair differently from run to run.
"""

import collections
import json
import re
import sys
import tomllib

TEXT = 160
# How many split messages a refusal lists, and how much of an ID it prints.
LISTED = 10
ID = 60

# The judge's arrows, as core_memory.arrows holds them: each arrow's inverse,
# and its type. A symmetric arrow has no inverse.
ARROWS = {
    "cause": ("cause-by", "leadsto"),
    "result": ("result-of", "leadsto"),
    "enables": ("enabled-by", "leadsto"),
    "implem": ("implorg", "leadsto"),
    "repl": ("repl-by", "leadsto"),
    "withdraws": ("withdrawn-by", "leadsto"),
    "has-pt": ("pt-of", "contains"),
    "consists": ("mkpt", "contains"),
    "same-memory": (None, "contains"),
    "note": ("isnotefor", "express"),
    "e.g.": ("ex", "express"),
    "i.e.": ("clarify", "express"),
    "attr": ("attr-of", "express"),
    "def": ("def-of", "express"),
    "source": ("source-of", "express"),
    "solution": ("issolution", "express"),
    "answers": ("answered-by", "express"),
    "confirms": ("confirmed-by", "express"),
    "see": (None, "near"),
    "sim": (None, "near"),
    "!confuse": (None, "near"),
    "!contradicts": (None, "near"),
}
# The arrows a first read holds for a check: those that end currency, and
# a contradiction.
HELD = ("repl", "withdraws", "!contradicts")
# What a check says of a memory, as its verdict is stored. `none` at a
# second read is the check's answer that the memory stands.
CHECKED = {"repl": "replaced", "withdraws": "withdrawn", "!contradicts": "disputed"}
# Every name an arrow goes by, forward or inverse, and its type.
TYPE_OF = {name: kind for arrow, (inverse, kind) in ARROWS.items() for name in (arrow, inverse) if name}
# The names of the arrows that end currency, either way: "ends" in a case.
ENDS = {"repl", "repl-by", "withdraws", "withdrawn-by"}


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


def by_scope(records):
    """The export's records, run by run: each record goes with the scope of
    the event it comes from."""
    records = list(records)
    event_scope = {r["event_id"]: r["key"]["scope"] for r in records if r["record_kind"] == "event"}
    chunk_scope = {
        r["chunk_id"]: event_scope.get(r["event_id"]) for r in records if r["record_kind"] == "chunk"
    }
    # A bead a judge made has no scope of its own: it has its members'.
    made_scope = {}
    for r in records:
        if r["record_kind"] == "edge" and r["to_bead"] in chunk_scope:
            made_scope.setdefault(r["from_bead"], chunk_scope[r["to_bead"]])

    def scope(r):
        kind = r["record_kind"]
        if kind == "event":
            return r["key"]["scope"]
        if kind in ("chunk", "chunk_read"):
            return chunk_scope.get(r["chunk_id"]) if kind == "chunk_read" else event_scope.get(r["event_id"])
        if kind == "verdict":
            return r.get("later_scope") or chunk_scope.get(r["later_bead"])
        if kind == "name_link":
            return r.get("a_scope") or chunk_scope.get(r["a_bead"])
        if kind == "edge":
            return chunk_scope.get(r["to_bead"]) or chunk_scope.get(r["from_bead"]) or made_scope.get(r["from_bead"])
        if kind == "bead":
            return made_scope.get(r["bead_id"])
        return None

    runs = collections.defaultdict(list)
    for r in records:
        s = scope(r)
        if s is not None:
            runs[s].append(r)
    # adversarial-2 before adversarial-10.
    key = lambda s: [int(p) if p.isdigit() else p for p in re.split(r"(\d+)", s)]
    return {s: runs[s] for s in sorted(runs, key=key)}


class Stored:
    """What one run stored, by message ID."""

    def __init__(self, records):
        kinds = collections.defaultdict(list)
        for record in records:
            kinds[record["record_kind"]].append(record)
        self.kinds = kinds
        events = {e["event_id"]: e["key"]["external_id"] for e in kinds["event"]}
        self.chunks = {c["chunk_id"]: c for c in kinds["chunk"]}
        by_message = collections.defaultdict(list)
        for chunk in sorted(kinds["chunk"], key=lambda c: c["ordinal"]):
            by_message[events.get(chunk["event_id"])].append(chunk["chunk_id"])
        self.by_message = dict(by_message)
        self.message_of = {c: m for m, cs in by_message.items() for c in cs}
        self.reads = {r["chunk_id"]: r for r in kinds["chunk_read"]}
        self.verdicts = collections.defaultdict(list)
        for v in kinds["verdict"]:
            self.verdicts[frozenset((v["earlier_bead"], v["later_bead"]))].append(v)
        # Whether a second read of this export is a check: from rubric
        # revision 8 it is asked whether each memory still stands, and
        # before that it was a first read made again.
        self.checks = any((v.get("judge") or {}).get("rubric_rev", 0) >= 8 for v in kinds["verdict"])
        # The arrows that wait for a check, that were written: after it,
        # if one was asked for.
        self.chains = [e for e in kinds["edge"] if e.get("arrow") in HELD]
        self.groups = [b for b in kinds["bead"] if b.get("bead_kind") == "group"]

    def bead(self, message):
        """A message's bead: its first chunk. None if it was not stored."""
        chunks = self.by_message.get(message)
        return chunks[0] if chunks else None

    def read(self, message):
        """What the reader said of a message: a type, `abstain:<reason>`, or
        `not read`."""
        said = []
        for chunk in self.by_message.get(message, []):
            r = self.reads.get(chunk)
            if r is None:
                said.append("not read")
            elif r.get("status") == "typed":
                said.append(r["type"]["key"])
            elif r.get("status") == "abstained":
                said.append(f"abstain:{r.get('reason', '?')}")
            else:
                said.append(str(r.get("status")))
        return said or ["not stored"]

    def name(self, bead, start, end):
        chunk = self.chunks.get(bead)
        if chunk is None:
            return "?"
        return chunk["text"].encode("utf-8")[start:end].decode("utf-8", "replace")


def token(v, a_bead):
    """A verdict, written from message a's side: `none`, `unsure`, or the
    arrow's name that makes "a <arrow> b" true."""
    arrow = v.get("arrow")
    if v["verdict"] in ("none", "unsure") or not arrow:
        return v["verdict"]
    inverse, _ = ARROWS.get(arrow, (None, None))
    if v.get("direction") == "undirected" or inverse is None:
        return arrow
    source = {
        "earlier_to_later": v["earlier_bead"],
        "later_to_earlier": v["later_bead"],
    }.get(v.get("direction"))
    return arrow if source == a_bead else inverse


def written(edge, a_bead):
    """A written arrow's name from message a's side, as `token` names a
    verdict's, so that which memory it ended can be read off. The two ways
    round of a contradiction say the same."""
    arrow = edge["arrow"]
    inverse, _ = ARROWS[arrow]
    return arrow if inverse is None or edge["from_bead"] == a_bead else inverse


def matches(tok, answers):
    """Whether a token is one of the answers: an arrow from a's side, a type
    (any arrow of it, either way, but a negative one), `ends` (an arrow that
    ends currency, either way), `none` or `unsure`. A negative arrow, `!`
    and all, says the two are not alike or cannot both hold, so it is only
    ever an answer by its own name."""
    positive_type = None if tok.startswith("!") else TYPE_OF.get(tok)
    return tok in answers or positive_type in answers or ("ends" in answers and tok in ENDS)


def read_right(case, said):
    got = said[0]
    if got in ("not read", "not stored"):
        return None
    if "not" in case:
        return all(s.split(":")[0] not in case["not"] for s in said)
    return all(s in case["expect"] or (s.startswith("abstain") and "abstain" in case["expect"]) for s in said)


def pair_right(pair, toks):
    """Whether what a judge said of a pair is right. It may give the two
    more than one arrow. `expect`: one of the arrows is among the answers.
    `not`: none of them is. A pair may carry both."""
    right = True
    if "expect" in pair:
        right = any(matches(tok, pair["expect"]) for tok in toks)
    if "not" in pair:
        right = right and not any(matches(tok, pair["not"]) for tok in toks)
    return right


def answer(case):
    parts = []
    if "expect" in case:
        parts.append(", ".join(case["expect"]))
    if "not" in case:
        parts.append("anything but " + ", ".join(case["not"]))
    return "; ".join(parts)


def typed_cases(cases):
    typed = list(cases.get("read", []))
    for thread in cases.get("thread", []):
        typed.extend(
            {**m, "probe": f"in thread {thread['id']}"} for m in thread["message"] if "expect" in m or "not" in m
        )
    return typed


class Scored:
    """One run, scored."""

    def __init__(self, cases, stored):
        self.stored = stored
        self.reads = []  # (case, said, right)
        for case in typed_cases(cases):
            said = stored.read(case["id"])
            self.reads.append((case, said, read_right(case, said)))
        self.pairs = []  # (thread, pair, first, second, right, chain)
        for thread in cases.get("thread", []):
            for pair in thread.get("pair", []):
                a, b = stored.bead(pair["a"]), stored.bead(pair["b"])
                found = stored.verdicts.get(frozenset((a, b)), []) if a and b else []
                first = [token(v, a) for v in found if v["read_no"] == 1]
                second = [token(v, a) for v in found if v["read_no"] == 2]
                if stored.checks:
                    second = [checked(t) for t in second]
                # Every arrow the first read gave the two, in the order
                # they were stored.
                tok = " + ".join(dict.fromkeys(first)) if first else None
                right = pair_right(pair, first) if first else None
                chain = next(
                    (written(e, a) for e in stored.chains if {e["from_bead"], e["to_bead"]} == {a, b}),
                    None,
                )
                self.pairs.append((thread, pair, tok, second, right, chain))

    def totals(self):
        reads = collections.Counter({True: "right", False: "wrong", None: "not read"}[r] for *_, r in self.reads)
        pairs = collections.Counter({True: "right", False: "wrong", None: "no verdict"}[p[4]] for p in self.pairs)
        return reads, pairs


def one_run(cases, run, reader_only=False):
    stored = run.stored
    reads, pairs = run.totals()
    w = ["# Adversarial cases\n"]
    w.append(
        f"- reader: **{reads['right']} right, {reads['wrong']} wrong** of {len(run.reads)}"
        + (f", {reads['not read']} not read" if reads["not read"] else "")
    )
    if not reader_only:
        w.append(
        f"- judge: **{pairs['right']} right, {pairs['wrong']} wrong** of {len(run.pairs)} pairs"
        + (
            f", {pairs['no verdict']} with no verdict (never shown, or every reply rejected)"
            if pairs["no verdict"]
            else ""
        )
        )
    w.append("\nThe expected answers are ours (cases.toml), not a benchmark's.\n")

    by_probe = collections.defaultdict(collections.Counter)
    for case, _, right in run.reads:
        by_probe[case["probe"]][{True: "right", False: "wrong", None: "not read"}[right]] += 1
    w.append("## The reader, by probe\n")
    w.append("| Probe | Right | Wrong | Not read |")
    w.append("|---|---|---|---|")
    for probe, counted in by_probe.items():
        w.append(f"| {probe} | {counted['right']} | {counted['wrong']} | {counted['not read']} |")
    w.append("")
    wrong_reads = [(case, said) for case, said, right in run.reads if right is False]
    if wrong_reads:
        w.append("### What the reader got wrong\n")
        for case, said in wrong_reads:
            w.append(f"- **{case['id']}** ({case['probe']}): “{short(case['text'])}”")
            w.append(f"  - said: {', '.join(said)}; right: {answer(case)}")
            if case.get("why"):
                w.append(f"  - {case['why']}")
        w.append("")

    if reader_only:
        return w
    w.append("## The judge, by thread\n")
    named = {
        frozenset((stored.bead(p["a"]), stored.bead(p["b"]))) for _, p, *_ in run.pairs
    }
    for thread in cases.get("thread", []):
        w.append(f"### {thread['id']}: {thread['probe']}\n")
        for m in thread["message"]:
            w.append(f"- {m['id']} {m['speaker']}: “{short(m['text'])}” ({', '.join(stored.read(m['id']))})")
        w.append("")
        for t, pair, tok, second, right, _ in run.pairs:
            if t is not thread:
                continue
            mark = {True: "right", False: "**wrong**", None: "no verdict"}[right]
            again = f"; {'check' if stored.checks else 'second read'}: {', '.join(second)}" if second else ""
            w.append(f"- {pair['a']} → {pair['b']}: {mark}. Said {tok or '-'}{again}; right: {answer(pair)}")
            if right is False and pair.get("why"):
                w.append(f"  - {pair['why']}")
        # Everything else the judge related among this thread's messages.
        beads = {stored.bead(m["id"]): m["id"] for m in thread["message"]}
        beads.pop(None, None)
        other = []
        for key, found in stored.verdicts.items():
            if key in named or not key <= set(beads):
                continue
            for v in found:
                if v["read_no"] == 1 and v["verdict"] != "none":
                    a, b = v["later_bead"], v["earlier_bead"]
                    other.append(f"{beads[a]} → {beads[b]}: {token(v, a)}")
        if other:
            w.append("- also said, unscored: " + "; ".join(sorted(other)))
        for same in thread.get("names", []):
            want = set(same["same"])
            hit = any(
                {stored.name(n["a_bead"], n["a_start"], n["a_end"]), stored.name(n["b_bead"], n["b_start"], n["b_end"])}
                == want
                for n in stored.kinds["name_link"]
                if {n["a_bead"], n["b_bead"]} <= set(beads)
            )
            w.append(f"- names {' = '.join(same['same'])}: {'linked' if hit else '**not linked**'}")
        for banned in thread.get("no_name", []):
            bad = [
                n
                for n in stored.kinds["name_link"]
                if banned["name"]
                in (stored.name(n["a_bead"], n["a_start"], n["a_end"]), stored.name(n["b_bead"], n["b_start"], n["b_end"]))
            ]
            w.append(f"- “{banned['name']}” linked to nothing: {'**no, linked**' if bad else 'right'}")
        made = [e for e in stored.chains if e["from_bead"] in beads and e["to_bead"] in beads]
        if made:
            w.append(
                "- written after a check: "
                + ", ".join(f"{beads[e['from_bead']]} {e['arrow']} {beads[e['to_bead']]}" for e in made)
            )
        w.append("")

    names = [
        f"“{stored.name(n['a_bead'], n['a_start'], n['a_end'])}” ({stored.message_of.get(n['a_bead'], '?')}) = "
        f"“{stored.name(n['b_bead'], n['b_start'], n['b_end'])}” ({stored.message_of.get(n['b_bead'], '?')})"
        for n in stored.kinds["name_link"]
    ]
    w.append("## Every name link\n")
    if names:
        w.extend(f"- {n}" for n in names)
    else:
        w.append("None.")
    return w


def checked(tok):
    """A check's verdict as the check said it. `none` at a second read is
    its answer that the memory stands."""
    if tok in ("none", "unsure"):
        return {"none": "stands", "unsure": "unsure"}[tok]
    forward = next((arrow for arrow, (inverse, _) in ARROWS.items() if tok in (arrow, inverse)), tok)
    return CHECKED.get(forward, tok)


def checks(runs):
    """What the checks of each run answered: the held arrows they gave
    again, those they did not, and every other memory they would have
    ended or put in dispute."""
    if not any(run.stored.checks for run in runs.values()):
        return []
    w = ["## The checks\n"]
    w.append(
        "An arrow that would end a memory, or put two in dispute, waits for a check, "
        "which is asked of every memory it is shown whether that memory still stands.\n"
    )
    w.append("| Run | Arrows held | Given again and written | Not given again | Other memories checked | Of those, not standing |")
    w.append("|---|---|---|---|---|---|")
    listed = []
    for name, run in runs.items():
        stored = run.stored
        say = lambda bead: stored.message_of.get(bead, "?")
        written = {(e["arrow"], frozenset((e["from_bead"], e["to_bead"]))) for e in stored.chains}
        held, again, others, moved = 0, 0, 0, 0
        for pair, found in stored.verdicts.items():
            first = [v for v in found if v["read_no"] == 1 and v.get("arrow") in HELD and v.get("note") == "awaits_second_read"]
            second = [v for v in found if v["read_no"] == 2]
            answers = [checked(v.get("arrow") or v["verdict"]) for v in second]
            later, earlier = (found[0]["later_bead"], found[0]["earlier_bead"])
            for v in first:
                held += 1
                if (v["arrow"], pair) in written:
                    again += 1
                else:
                    listed.append(
                        f"- {name}: {say(later)} and {say(earlier)}: first read `{v['arrow']}`, "
                        f"check {', '.join(answers) or 'not made'}"
                    )
            if second and not first:
                others += 1
                if any(a not in ("stands", "unsure") for a in answers):
                    moved += 1
                    listed.append(
                        f"- {name}: {say(later)} and {say(earlier)}: no arrow was held, check {', '.join(answers)}"
                    )
        w.append(f"| {name} | {held} | {again} | {held - again} | {others} | {moved} |")
    w.append("")
    if listed:
        w.append("Where a check did not give a held arrow again, or gave one no read had held:\n")
        w.extend(sorted(listed))
        w.append("")
    return w


def several_runs(cases, runs, reader_only=False):
    n = len(runs)
    w = [f"# Adversarial cases, {n} runs\n"]
    if reader_only:
        w.append("| Run | Reader right |")
        w.append("|---|---|")
    else:
        w.append("| Run | Reader right | Judge right | Wrong | No verdict |")
        w.append("|---|---|---|---|---|")
    for name, run in runs.items():
        reads, pairs = run.totals()
        row = f"| {name} | {reads['right']} of {len(run.reads)} |"
        if not reader_only:
            row += f" {pairs['right']} of {len(run.pairs)} | {pairs['wrong']} | {pairs['no verdict']} |"
        w.append(row)
    w.append("\nThe expected answers are ours (cases.toml), not a benchmark's.\n")
    first = next(iter(runs.values()))
    if reader_only:
        return w + reader_misses(runs, first, n)

    w.append("## The judge, pair by pair\n")
    w.append("Each run's verdict of its first read, as a's arrow to b; an arrow that waits for a check and was written, after a `→`.\n")
    for i, (thread, pair, *_) in enumerate(first.pairs):
        said, right = [], 0
        for run in runs.values():
            _, _, tok, _, ok, chain = run.pairs[i]
            right += ok is True
            said.append((tok or "no verdict") + (f" → {chain}" if chain else ""))
        mark = f"**{right} of {n}**" if right < n else f"{right} of {n}"
        w.append(f"- {thread['id']} {pair['a']} → {pair['b']} ({thread['probe']}): {mark}. {'; '.join(said)}. Right: {answer(pair)}")
    w.append("")

    groups = {name: len(run.stored.groups) for name, run in runs.items()}
    w.append(f"Group beads (memories the judge joined): {', '.join(f'{k} {v}' for k, v in groups.items())}.\n")
    return w + checks(runs) + reader_misses(runs, first, n)


def reader_misses(runs, first, n):
    w = ["## The reader: cases not right in every run\n"]
    cases_seen = [case for case, *_ in first.reads]
    shown = 0
    for i, case in enumerate(cases_seen):
        answers = [run.reads[i] for run in runs.values()]
        right = sum(1 for *_, ok in answers if ok is True)
        if right == n:
            continue
        shown += 1
        said = "; ".join(", ".join(s) for _, s, _ in answers)
        w.append(f"- **{case['id']}** ({case['probe']}) {right} of {n}: “{short(case['text'])}” Said: {said}. Right: {answer(case)}")
    if not shown:
        w.append("None.")
    return w


def one_line(text):
    """`text` with every character that would not print as itself escaped,
    so a line break in an ID never starts a new line, cut to ID characters."""
    out = []
    for ch in text:
        if ch.isprintable():
            out.append(ch)
        elif ch in "\n\r\t":
            out.append({"\n": "\\n", "\r": "\\r", "\t": "\\t"}[ch])
        elif ord(ch) < 0x100:
            out.append(f"\\x{ord(ch):02x}")
        elif ord(ch) < 0x10000:
            out.append(f"\\u{ord(ch):04x}")
        else:
            out.append(f"\\U{ord(ch):08x}")
    return "".join(out)[:ID]


def refuse_split_messages(cases, stored):
    """Exits, scoring nothing, if a case message was stored as more than one
    chunk in any run. The judge is scored on each message's first chunk, so a
    verdict on a later one would be reported as no verdict. What is printed
    is IDs from cases.toml and counts, never text; IDs are printed on one
    line, escaped, and cut. A message that is both a read case and in a
    thread is listed as the thread's, at the read case's place."""
    labels = {m["id"]: "read case" for m in cases.get("read", [])}
    for thread in cases.get("thread", []):
        for m in thread["message"]:
            labels[m["id"]] = f"thread {one_line(thread['id'])}, message"
    split = []
    for message, label in labels.items():
        chunks = max(len(run.by_message.get(message, [])) for run in stored.values())
        if chunks > 1:
            split.append(f"  {label} {one_line(message)}: {chunks} chunks")
    if not split:
        return
    w = [
        "score.py: cannot score this export: a case message was stored as more than one chunk. "
        "The judge's verdict on a pair is scored on each message's first chunk only, so a verdict "
        'on a later chunk would be reported as "no verdict". Every case message must fit in one '
        "chunk (4096 bytes under run.sh's profile); shorten the message, or score an export where it does. "
        "(--reader-only is not refused.)"
    ]
    w.extend(split[:LISTED])
    if len(split) > LISTED:
        w.append(f"  ... and {len(split) - LISTED} more")
    sys.exit("\n".join(w))


def main(cases_path, export, reader_only=False):
    with open(cases_path, "rb") as f:
        cases = tomllib.load(f)
    stored = {name: Stored(records) for name, records in by_scope(lines(export)).items()}
    if not stored:
        sys.exit("score.py: the export holds no events")
    if not reader_only:
        refuse_split_messages(cases, stored)
    runs = {name: Scored(cases, s) for name, s in stored.items()}
    if len(runs) == 1:
        w = one_run(cases, next(iter(runs.values())), reader_only)
        if not reader_only and checks(runs):
            w += [""] + checks(runs)
    else:
        w = several_runs(cases, runs, reader_only)
    print("\n".join(w))


if __name__ == "__main__":
    args = sys.argv[1:]
    reader_only = "--reader-only" in args
    args = [a for a in args if a != "--reader-only"]
    if len(args) != 2:
        sys.exit(__doc__)
    main(*args, reader_only=reader_only)
