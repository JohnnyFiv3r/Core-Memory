"""Can a history be recovered from memory? No model, no database, no network.

    recover.py <export.jsonl> --cases <cases.toml>
    recover.py <export.jsonl> --journal <journal.toml>
    recover.py <export.jsonl> --pairs <pairs.json> [--hits <hits.json>]
               [--budgets 3,5,10] [--bands 5,48]

A pair is two statements of one history: a later one that changes, settles,
carries out or reports on an earlier one. Starting from one of the two, this
asks whether the other is brought back, each way allowed the same number of
statements:

  search           the statements whose words are most like the starting one's
  near             the statements next to it in time
  search and near  the two taken in turn, nearest first: the best that can be
                   done with no judge
  arrows           the statements a judge related to it, one step away and
                   then two
  arrows, then search and near
                   how a caller uses the engine: what the arrows give, filled
                   up from the other two in turn

The first three need no judge, so they are what a judge's arrows have to
beat. It looks back from the later statement, at earlier ones only, and
forward from the earlier statement, at later ones only, so no way spends its
allowance on the wrong side.

The export is `core-memory export` of a store a judge has read. Statements
are named by the `external_id` their source gave them, and only IDs and
counts are printed, never text.

--cases takes the hard cases' pairs: those a case expects to be related are
the histories, and those it expects not to be are the controls.

--pairs takes a list of {"id", "earlier", "later"}, with "kind": "control"
for two statements that should not be related. A history of more than two
statements is {"id", "statements": [...]}, in order: each statement and the
one before it are a pair, and the history is also counted whole, as brought
back when every earlier statement of it comes back from its last.

--journal takes the working log's histories and controls, in the same way.

A history may also name which of its statements it undoes ("undone": a
later one replaces, corrects, withdraws or refutes it) and which a reader
could take as undone and should not ("stands"). A search brings an undone
statement back like any other. A judged store can say it no longer stands,
and the report counts where it does.

--hits replaces the search with a real one. It maps a statement's
`external_id` to the IDs a search for that statement's text returned, best
first: {"D5:4": ["D3:1", "D4:9"]}. Without it the search is a standard word
ranking (BM25, with light stemming) over the export's own text.
"""

import argparse
import collections
import json
import math
import re
import sys
import tomllib

# An answer that says two statements are not related.
UNRELATED = {"none", "unsure"}
# The arrows that end the statement they point at, and the one that opens a
# dispute between two (docs/architecture.md, "The arrows").
ENDS = {"repl", "withdraws"}
DISPUTES = {"!contradicts"}
STOP = set(
    "a an the and or but if of to in on at for with from by is are was were be been am i you he she it "
    "we they me my your his her our their this that these those do does did have has had not no so as "
    "just really very too also can will would could should what when where who how why about up out "
    "there here then than them some any all".split()
)


def stem(word):
    for suffix in ("ingly", "edly", "ing", "ies", "ied", "ed", "es", "ly", "s"):
        if len(word) > len(suffix) + 2 and word.endswith(suffix):
            return word[: -len(suffix)] + ("y" if suffix in ("ies", "ied") else "")
    return word


def words(text):
    return [stem(w) for w in re.findall(r"[a-z0-9']+", text.lower()) if w not in STOP]


def scores(query, docs, df, mean):
    """How well each of `docs` matches the words of `query`, by BM25, for
    those that share a word with it. `df` is in how many of them each word
    is found, and `mean` their mean length."""
    query, n = set(query), len(docs)
    score = {}
    for x, doc in docs.items():
        if not doc:
            continue
        tf, s = collections.Counter(doc), 0.0
        for w in query & tf.keys():
            idf = math.log(1 + (n - df[w] + 0.5) / (df[w] + 0.5))
            s += idf * tf[w] * 2.2 / (tf[w] + 1.2 * (0.25 + 0.75 * len(doc) / mean))
        if s > 0:
            score[x] = s
    return score


class Store:
    """One scope of an export: its statements in time order, their text, and
    the judge's arrows as a graph over statements and groups."""

    def __init__(self, records, scope):
        events = [r for r in records if r["record_kind"] == "event" and r["key"]["scope"] == scope]
        events.sort(key=lambda r: (r.get("time_at") or "", r["seq"]))
        self.ids = [r["key"]["external_id"] for r in events]
        self.pos = {x: i for i, x in enumerate(self.ids)}
        by_event = {r["event_id"]: r["key"]["external_id"] for r in events}
        # A chunk's bead has the chunk's ID; a tool call's has its event's.
        bead = dict(by_event)
        text = collections.defaultdict(list)
        for r in records:
            if r["record_kind"] == "chunk" and r["event_id"] in by_event:
                bead[r["chunk_id"]] = by_event[r["event_id"]]
                text[by_event[r["event_id"]]].append((r["ordinal"], r.get("text", "")))
        self.docs = {x: words(" ".join(t for _, t in sorted(text[x]))) for x in self.ids}
        groups = {r["bead_id"] for r in records if r["record_kind"] == "bead" and r.get("bead_kind") == "group"}
        self.next = collections.defaultdict(set)
        self.arrows = 0
        # What the store says of a statement's standing: "ended" or "in dispute".
        self.marked = {}
        for r in records:
            if r["record_kind"] != "edge":
                continue
            ends = [bead.get(b) or (("group", b) if b in groups else None) for b in (r["from_bead"], r["to_bead"])]
            if None in ends or ends[0] == ends[1]:
                continue
            self.arrows += 1
            if r.get("arrow") in ENDS and isinstance(ends[1], str):
                self.marked[ends[1]] = "ended"
            elif r.get("arrow") in DISPUTES:
                for x in ends:
                    if isinstance(x, str):
                        self.marked.setdefault(x, "in dispute")
            self.next[ends[0]].add(ends[1])
            self.next[ends[1]].add(ends[0])
        self.df = collections.Counter(w for d in self.docs.values() for w in set(d))
        self.mean = sum(len(d) for d in self.docs.values()) / max(len(self.docs), 1)

    def reached(self, start):
        """The statements one step from `start` along arrows, then those two
        steps away. A group is a step: two statements of one group are two
        steps apart."""
        seen, edge, steps = {start}, {start}, []
        for _ in range(2):
            edge = {m for n in edge for m in self.next[n] if m not in seen}
            seen |= edge
            steps.append([m for m in edge if isinstance(m, str)])
        return steps

    def ranked(self, start):
        """Every other statement that shares a word with `start`, best first."""
        score = scores(self.docs[start], self.docs, self.df, self.mean)
        score.pop(start, None)
        return sorted(score, key=lambda x: (-score[x], self.pos[x]))


def cases_pairs(path):
    with open(path, "rb") as f:
        cases = tomllib.load(f)
    pairs = []
    for thread in cases.get("thread", []):
        for i, pair in enumerate(thread.get("pair", []), 1):
            if "expect" in pair:
                related = any(a not in UNRELATED for a in pair["expect"])
                control = all(a in UNRELATED for a in pair["expect"])
            else:
                related, control = "none" in pair.get("not", []), False
            if related or control:
                pairs.append(
                    {"id": f"{thread['id']}#{i}", "earlier": pair["a"], "later": pair["b"],
                     "kind": "history" if related else "control"}
                )
    return pairs


def journal_pairs(path):
    with open(path, "rb") as f:
        journal = tomllib.load(f)
    entries = [{"id": h["id"], "statements": h["statements"], "reach": h.get("reach"),
                "undone": h.get("undone", []), "stands": h.get("stands", [])}
               for h in journal.get("history", [])]
    entries += [{"id": c["id"], "earlier": c["a"], "later": c["b"], "kind": "control"}
                for c in journal.get("control", [])]
    return entries


def spread(entries):
    """The pairs of `entries`, and the histories given whole. A history of
    several statements gives a pair for each statement and the one before
    it."""
    pairs, whole = [], []
    for entry in entries:
        if "statements" not in entry:
            pairs.append(entry)
            continue
        named = entry["statements"]
        whole.append({"id": entry["id"], "statements": list(named), "reach": entry.get("reach"),
                      "undone": list(entry.get("undone", [])), "stands": list(entry.get("stands", []))})
        for i, (earlier, later) in enumerate(zip(named, named[1:]), 1):
            pairs.append({"id": entry["id"] if len(named) == 2 else f"{entry['id']}#{i}",
                          "earlier": earlier, "later": later})
    return pairs, whole


def in_turn(first, second, count):
    """The first `count` of two lists taken in turn, each statement once."""
    got, seen = [], set()
    for i in range(max(len(first), len(second))):
        for ranked in (first, second):
            if i < len(ranked) and ranked[i] not in seen:
                seen.add(ranked[i])
                got.append(ranked[i])
        if len(got) >= count:
            break
    return got[:count]


WAYS = ("search", "near", "search and near", "arrows", "arrows, then search and near")
HEAD = "Search | Near in time | Search and near | Arrows | Arrows, then search and near"


def report(store, pairs, whole, hits, budgets, bands, scope):
    w = [f"## {scope}\n"]
    known = [p for p in pairs if p["earlier"] in store.pos and p["later"] in store.pos]
    for p in known:
        if store.pos[p["earlier"]] > store.pos[p["later"]]:
            p["earlier"], p["later"] = p["later"], p["earlier"]
    histories = [p for p in known if p.get("kind") != "control"]
    controls = [p for p in known if p.get("kind") == "control"]
    w.append(
        f"{len(store.ids)} statements, {store.arrows} arrows between them. {len(histories)} pairs and "
        f"{len(controls)} controls; {len(pairs) - len(known)} name a statement this scope does not hold.\n"
    )

    def returned(start, back):
        """What each way returns when started from `start`, best first."""
        side = (lambda x: store.pos[x] < store.pos[start]) if back else (lambda x: store.pos[x] > store.pos[start])
        near = sorted((x for x in store.ids if side(x)), key=lambda x: abs(store.pos[x] - store.pos[start]))
        search = [x for x in (hits[start] if hits is not None else store.ranked(start)) if x in store.pos and side(x)]
        arrows = []
        for step in store.reached(start):
            arrows += sorted((x for x in step if side(x)), key=lambda x: abs(store.pos[x] - store.pos[start]))
        # Enough of the two in turn to fill what the arrows leave.
        turn = in_turn(near, search, budgets[-1] + len(arrows))
        both = arrows + [x for x in turn if x not in arrows]
        return dict(zip(WAYS, (search, near, turn, arrows, both)))

    def brought_back(start, target, back):
        """For each budget, which ways return `target` when started from `start`."""
        got = returned(start, back)
        return {b: {name: target in got[name][:b] for name in WAYS} for b in budgets}

    ways = WAYS
    for back, title in ((True, "Looking back from the later statement"), (False, "Looking forward from the earlier statement")):
        got = [brought_back(p["later"], p["earlier"], True) if back else brought_back(p["earlier"], p["later"], False)
               for p in histories]
        w.append(f"### {title}\n")
        w.append(f"The other statement was brought back, of {len(histories)}:\n")
        w.append(f"| Statements allowed | {HEAD} |")
        w.append("|---|---|---|---|---|---|")
        for b in budgets:
            w.append(f"| {b} | " + " | ".join(str(sum(g[b][name] for g in got)) for name in ways) + " |")
        w.append("")
        if back and histories:
            top = budgets[-1]
            w.append(f"By how far apart the two are, at {top} allowed:\n")
            w.append(f"| Statements apart | Pairs | {HEAD} |")
            w.append("|---|---|---|---|---|---|---|")
            edges = [0, *bands, None]
            for lo, hi in zip(edges, edges[1:]):
                mine = [g for p, g in zip(histories, got)
                        if lo < store.pos[p["later"]] - store.pos[p["earlier"]] <= (hi if hi is not None else 10**9)]
                name = f"{lo + 1} to {hi}" if hi is not None else f"more than {lo}"
                w.append(f"| {name} | {len(mine)} | " + " | ".join(str(sum(g[top][n] for g in mine)) for n in ways) + " |")
            w.append("")

    # A history given whole: from its last statement, does every earlier
    # one come back, each way allowed the same number as before.
    told = []
    for h in whole:
        if all(x in store.pos for x in h["statements"]) and len(h["statements"]) > 1:
            told.append({**h, "statements": sorted(h["statements"], key=store.pos.get)})
    if told:
        counts = []
        for h in told:
            *earlier, last = h["statements"]
            got = returned(last, True)
            counts.append({b: {name: sum(x in got[name][:b] for x in earlier) for name in ways} for b in budgets})
        owed = sum(len(h["statements"]) - 1 for h in told)
        w.append("### Whole histories\n")
        w.append(
            f"From a history's last statement, every earlier statement of it was brought back, of {len(told)}. "
            f"In brackets, the earlier statements brought back, of {owed}:\n"
        )
        w.append(f"| Statements allowed | {HEAD} |")
        w.append("|---|---|---|---|---|---|")

        def cell(rows, b, name):
            all_of = sum(c[b][name] == len(h["statements"]) - 1 for h, c in rows)
            return f"{all_of} ({sum(c[b][name] for _, c in rows)})"

        rows = list(zip(told, counts))
        for b in budgets:
            w.append(f"| {b} | " + " | ".join(cell(rows, b, name) for name in ways) + " |")
        w.append("")
        reaches = [r for r in dict.fromkeys(h["reach"] for h in told) if r]
        if reaches:
            top = budgets[-1]
            w.append(f"By how far a history reaches, at {top} allowed:\n")
            w.append(f"| Reach | Histories | {HEAD} |")
            w.append("|---|---|---|---|---|---|---|")
            for reach in reaches:
                mine = [(h, c) for h, c in rows if h["reach"] == reach]
                w.append(f"| {reach} | {len(mine)} | " + " | ".join(cell(mine, top, name) for name in ways) + " |")
            w.append("")

    # What a history undid, and whether the store says so. A search has no
    # way to say it, so there is nothing to compare: the count is the
    # judge's alone.
    undone = [(x, h["id"]) for h in whole for x in h["undone"] if x in store.pos]
    stands = [(x, h["id"]) for h in whole for x in h["stands"] if x in store.pos]
    if undone or stands:
        def named(rows):
            return ", ".join(f"{x} ({store.marked[x]})" if x in store.marked else x for x, _ in rows)

        said = [row for row in undone if row[0] in store.marked]
        unsaid = [row for row in undone if row[0] not in store.marked]
        wrong = [row for row in stands if row[0] in store.marked]
        listed = {x for x, _ in undone + stands}
        other = [(x, None) for x in store.ids if x in store.marked and x not in listed]
        w.append("### What no longer stands\n")
        w.append(
            "A statement its own history undid: replaced, corrected, withdrawn or refuted. A search brings it "
            "back like any other. The store says so where an arrow ended it or a dispute is open on it.\n"
        )
        w.append(f"- Undone, and the store says so: {len(said)} of {len(undone)}"
                 + (f": {named(said)}" if said else "") + ".")
        if unsaid:
            w.append(f"- Undone, and the store does not say: {named(unsaid)}.")
        w.append(f"- Still stands, and the store says otherwise: {len(wrong)} of {len(stands)}"
                 + (f": {named(wrong)}" if wrong else "") + ".")
        w.append(f"- Marked by the store and named in neither list: {named(other) if other else 'none'}.\n")

    # One step is an arrow between two statements a case says are not
    # related. Two steps may be right: both related to a third.
    for steps, name in ((1, "an arrow joins"), (2, "the arrows reach within two steps")):
        joined = [p for p in controls if p["earlier"] in {x for s in store.reached(p["later"])[:steps] for x in s}]
        w.append(f"**Controls {name}:** {len(joined)} of {len(controls)}"
                 + (": " + ", ".join(p["id"] for p in joined) if joined else "") + ".\n")

    w.append("Each pair: how far apart, steps along arrows (`-` when more than two), place in the search.\n")
    for p in histories:
        steps = store.reached(p["later"])
        step = next((str(i) for i, s in enumerate(steps, 1) if p["earlier"] in s), "-")
        search = [x for x in (hits[p["later"]] if hits is not None else store.ranked(p["later"]))
                  if x in store.pos and store.pos[x] < store.pos[p["later"]]]
        place = search.index(p["earlier"]) + 1 if p["earlier"] in search else "-"
        apart = store.pos[p["later"]] - store.pos[p["earlier"]]
        w.append(f"- {p['id']}: {p['earlier']} and {p['later']}, {apart} apart, arrows {step}, search {place}")
    w.append("")
    return "\n".join(w)


def main():
    ap = argparse.ArgumentParser(usage=__doc__)
    ap.add_argument("export")
    ap.add_argument("--cases")
    ap.add_argument("--pairs")
    ap.add_argument("--journal")
    ap.add_argument("--hits")
    ap.add_argument("--budgets", default="3,5,10")
    ap.add_argument("--bands", default="5,48")
    args = ap.parse_args()
    if sum(map(bool, (args.cases, args.pairs, args.journal))) != 1:
        sys.exit("recover.py: give --cases, --journal or --pairs, one of them")
    records = []
    with open(args.export, encoding="utf-8") as f:
        for line in f:
            try:
                value = json.loads(line)
            except json.JSONDecodeError:
                continue
            if isinstance(value, dict) and "record_kind" in value:
                records.append(value)
    if args.cases:
        entries = cases_pairs(args.cases)
    elif args.journal:
        entries = journal_pairs(args.journal)
    else:
        with open(args.pairs, encoding="utf-8") as f:
            entries = json.load(f)
    pairs, whole = spread(entries)
    hits = None
    if args.hits:
        with open(args.hits, encoding="utf-8") as f:
            hits = collections.defaultdict(list, json.load(f))
    budgets = sorted(int(b) for b in args.budgets.split(","))
    bands = sorted(int(b) for b in args.bands.split(","))
    scopes = sorted({r["key"]["scope"] for r in records if r["record_kind"] == "event"})
    print("# Recovering a history\n")
    print("Search: " + ("the ranking given with --hits." if hits is not None else "a word ranking computed from the export's text.") + "\n")
    for scope in scopes:
        print(report(Store(records, scope), [dict(p) for p in pairs], whole, hits, budgets, bands, scope))


if __name__ == "__main__":
    main()
