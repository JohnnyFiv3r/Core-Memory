"""Does a judge that may search older memory find what led to a statement?

    explore.py <export.jsonl> --model <model>
               (--cases <cases.toml> | --journal <journal.toml> | --pairs <pairs.json>)
               [--driver <driver.py>] [--effort medium]
               [--also <events.jsonl> ...]
               [--window 48] [--searches 6] [--results 8] [--out <details.jsonl>]

This calls a live model and costs money. recover.py, beside it, does not.

A judge is shown the statements nearest a new one. What led to the new one
may lie further back than that, and seldom in the same words, so one search
by the new statement's words does not find it either. Here the judge looks
for itself. For the later statement of each pair that lies further apart
than the window, it is shown that statement and the five before it, and may
search everything older, a set number of times. It must search: it may write
an arrow only to a statement a search of its own returned. Each search names
the arrow it is looking to write and gives the earlier statement it supposes
is at the other end of that arrow, written out as it would have been said.
The words of that supposed statement are what is searched by.

The arrows are the six by which an earlier statement leads to a later one
(docs/architecture.md, "The arrows"), named from the later statement's side:

  cause-by    something earlier brought this about
  result-of   this is what came of an earlier action, fix, call or test
  enabled-by  something earlier had to be in place for this
  implem      this carries out an earlier decision, plan or request
  repl        this replaces what an earlier statement said of the same matter
  withdraws   this takes an earlier statement back

Nothing else can be written, so a statement that is only about the same
subject gets no arrow.

What is searched is the export's statements that lie more than the window
before the new one, with those of every --also file: SourceEvents as
`core-memory ingest` takes them, of material that has nothing to do with
the export, to stand for a store of real size. Text, JSON and tool calls
are all searched, and a line that lacks a field an event must have stops
the run. The search is recover.py's
word ranking. Each statement is shown under an ID that says nothing of
where it came from.

The report sets the judge's searches beside one search by the new
statement's own words: in its first 2, its first --results and its first
--searches times --results statements. The last is the most the judge could
be shown, not what it was shown: one that searched less saw fewer. Only
IDs and counts are printed, never text. --out keeps, for each statement,
the searches the judge made and its reply. Those repeat words of the
source, so keep that file where the export is kept.

--pairs, --cases and --journal are recover.py's. A control is two
statements that should not be related: an arrow to one is a wrong arrow.
A pair of --pairs may also carry a "label", any words of your own for the
kind of history it is, and the histories are then counted by label as well.
Not every history is one of the six arrows: a later statement that says an
earlier one again, or enlarges on it, did not come of it.

--model is the model's name as its provider knows it. Without --driver the
model is called through the Anthropic SDK (`pip install anthropic`), with
the key in CORE_MEMORY_ANTHROPIC_KEY or, failing that, wherever the SDK
looks. --driver names a file of your own to call another provider: it
defines `Driver`, as `Anthropic` below does.
"""

import argparse
import collections
import hashlib
import importlib.util
import json
import os
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent

# The arrows by which an earlier statement leads to a later one, as the
# later statement gives them, and what a search for each one looks for.
ARROWS = {
    "cause-by": "Something earlier brought this about. Look for the event, the problem, the wish or the "
                "remark that led to it.",
    "result-of": "This is what came of something earlier. Look for the action, the attempt, the fix, the "
                 "call or the test whose outcome this is.",
    "enabled-by": "Something earlier had to be in place for this to happen. Look for it.",
    "implem": "This carries out something earlier. Look for the decision, the plan, the promise or the "
              "request.",
    "repl": "This replaces what an earlier statement said of the very same matter. Look for the date, the "
            "figure, the choice or the decision that no longer holds.",
    "withdraws": "This takes an earlier statement back and puts nothing in its place. Look for the plan, "
                 "the claim or the offer.",
}
# An arrow that ends the statement it points at.
ENDS = {"repl", "withdraws"}

SYSTEM = """You read one new statement as it arrives in a long record of what people said and did. You are shown the few statements just before it. Everything older is in a store you cannot see, and that store also holds a great deal that has nothing to do with these people.

Your job is to find what led to the new statement. You write arrows from it to earlier statements, and only these six:

{arrows}

You can write an arrow only to a statement you have found, so you must search. `search_memory` takes the arrow you are looking to write and the earlier statement you are looking for, written out as you suppose it was said. It returns up to {results} earlier statements that share its words, the most telling first. You have {searches} searches.

How to search:
- Start by going through the six arrows. For each one the new statement could carry, suppose the earlier statement at the other end of it, and search for that. Make these first searches together, in one go. Leave an arrow out only when it cannot apply: a statement that reports no outcome needs no "result-of" search, and one that changes nothing needs no "repl" search.
- Write the supposed statement as its speaker would have said it at the time, before any of this had happened. What led to a statement seldom shares its words. For "the server is on a larger machine now", a "cause-by" search is "the nightly job ran out of memory again", and an "implem" search is "we should move the server to a bigger machine". The new statement's own words find only what resembles it. They are right only for "repl" and "withdraws", which are about the very same matter.
- When a search brings back nothing that fits an arrow the statement should have an end for, suppose the earlier statement differently and search once more before you give the arrow up.

What to write:
- Every arrow that holds. One statement can follow from several earlier ones, and by different arrows.
- No arrow to an earlier statement that is only about the same subject, the same person or the same kind of thing. That is not what led to this one.
- No arrow to what other people said about other lives.

When you have searched, reply with JSON and nothing else:
{{"arrows": [{{"to": "<id>", "arrow": "<one of the six>"}}]}}
Give an empty list if nothing you found led to this statement."""

TOOL = {
    "name": "search_memory",
    "description": "Search older memory for the statement at the other end of one arrow. Returns the earlier "
                   "statements that share the most telling words with what you suppose it said.",
    "parameters": {
        "type": "object",
        "properties": {
            "arrow": {"type": "string", "enum": list(ARROWS),
                      "description": "The arrow you are looking to write from the new statement."},
            "earlier_statement": {"type": "string",
                                  "description": "The earlier statement you are looking for, written out in full "
                                                 "as its speaker would have said it then."},
        },
        "required": ["arrow", "earlier_statement"],
        "additionalProperties": False,
    },
}

NOT_SEARCHED = ("You have not searched, and an arrow can only be written to a statement a search returned. "
                "Go through the six arrows and search for each one this statement could carry. Then answer.")
NO_SEARCHES_LEFT = "No searches are left. Give your answer now."
NO_STATEMENT = ("Write out the earlier statement you are looking for, in earlier_statement. This search was not "
                "made.")
NOT_AN_ARROW = "Name the arrow this search is for, one of: " + ", ".join(ARROWS) + ". This search was not made."


class Anthropic:
    """A driver: one conversation with a model at a time. A driver of your
    own, given with --driver, has these four methods and is called `Driver`.

    begin(system, tool, user) starts a conversation. `tool` is the search
    tool: its name, description and the JSON Schema of its `parameters`.
    turn() asks the model once and returns what it did:
        {"searches": [{"id", "input"}], "text": str,
         "input_tokens": int, "cached_tokens": int, "output_tokens": int}
    A search is one call of the tool: an ID to answer it by, and the input
    the model gave, as the tool's `parameters` describe it. `input_tokens`
    counts everything sent, read from a cache or not.
    results(list) answers every search of the last turn: [{"id", "content"}].
    say(text) sends a further message of the user's.
    """

    def __init__(self, model, effort):
        try:
            import anthropic
        except ImportError:
            sys.exit("explore.py: the Anthropic SDK is not installed (pip install anthropic), and no --driver was given")
        key = os.environ.get("CORE_MEMORY_ANTHROPIC_KEY")
        self.client = anthropic.Anthropic(api_key=key) if key else anthropic.Anthropic()
        self.model, self.effort = model, effort

    def begin(self, system, tool, user):
        self.system = system
        self.tools = [{"name": tool["name"], "description": tool["description"],
                       "input_schema": tool["parameters"], "strict": True}]
        self.messages = [{"role": "user", "content": user}]

    def turn(self):
        response = self.client.messages.create(
            model=self.model, max_tokens=8000, system=self.system, tools=self.tools,
            messages=self.messages, thinking={"type": "adaptive"},
            output_config={"effort": self.effort}, cache_control={"type": "ephemeral"},
        )
        # The reply goes back as it came, thinking included.
        self.messages.append({"role": "assistant", "content": response.content})
        usage = response.usage
        cached = usage.cache_read_input_tokens or 0
        return {
            "searches": [{"id": b.id, "input": b.input} for b in response.content if b.type == "tool_use"],
            "text": "".join(b.text for b in response.content if b.type == "text"),
            "input_tokens": usage.input_tokens + cached + (usage.cache_creation_input_tokens or 0),
            "cached_tokens": cached,
            "output_tokens": usage.output_tokens,
        }

    def results(self, results):
        self.messages.append({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": r["id"], "content": r["content"]} for r in results]})

    def say(self, text):
        self.messages.append({"role": "user", "content": text})


def load(path, name):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


# recover.py reads the export, the pairs and the words of a statement. With
# `python3 -I` the script's own directory is not on the path, so it is
# loaded by where it is.
recover = load(HERE / "recover.py", "recover")


def handle(key):
    """A name for a statement that says nothing of where it came from or
    when it was said."""
    return "M" + hashlib.sha256(key.encode()).hexdigest()[:10]


class Memory:
    """What can be searched from one new statement: the export's statements
    more than the window before it, and the --also statements. Ranked as
    recover.py ranks."""

    def __init__(self, store, later, window, also):
        self.docs = {x: store.docs[x] for x in store.ids if store.pos[later] - store.pos[x] > window}
        self.own = set(self.docs)
        self.docs.update(also)
        self.df = collections.Counter(w for d in self.docs.values() for w in set(d))
        self.mean = sum(len(d) for d in self.docs.values()) / max(len(self.docs), 1)
        self.by_handle = {handle(x): x for x in self.docs}
        if len(self.by_handle) != len(self.docs):
            sys.exit("explore.py: two statements were given one ID; say so in an issue, with the counts printed above")

    def ranked(self, query):
        score = recover.scores(query, self.docs, self.df, self.mean)
        return sorted(score, key=lambda x: (-score[x], handle(x)))


def explore(driver, memory, shown_text, speaker, user, searches, results):
    """One new statement: the judge's searches, and the arrows it wrote to
    what they returned. Whatever the judge does, it ends."""
    driver.begin(SYSTEM.format(arrows="\n".join(f'- "{a}": {what}' for a, what in ARROWS.items()),
                               results=results, searches=searches), TOOL, user)
    seen, asked, wrote = [], [], []
    made = told = calls = dropped = 0
    tokens = collections.Counter()
    text = ""
    while calls < searches + 4:
        reply = driver.turn()
        calls += 1
        for k in ("input_tokens", "cached_tokens", "output_tokens"):
            tokens[k] += int(reply.get(k) or 0)
        if reply["searches"]:
            answers = []
            for s in reply["searches"]:
                given = s.get("input") if isinstance(s.get("input"), dict) else {}
                arrow, query = given.get("arrow"), given.get("earlier_statement")
                if not isinstance(arrow, str) or arrow not in ARROWS:
                    content = NOT_AN_ARROW
                elif not isinstance(query, str) or not query.strip():
                    content = NO_STATEMENT
                elif made >= searches:
                    content = NO_SEARCHES_LEFT
                else:
                    made += 1
                    hits = memory.ranked(recover.words(query))[:results]
                    asked.append({"arrow": arrow, "query": query, "returned": hits})
                    seen.extend(hits)
                    content = json.dumps([{"id": handle(x), "said_by": speaker(x), "text": shown_text(x)}
                                          for x in hits], ensure_ascii=False)
                answers.append({"id": s["id"], "content": content})
            driver.results(answers)
            continue
        text = reply.get("text") or ""
        if made == 0 and told == 0:
            # An answer with no search behind it is not taken. It is asked
            # for once more, and a judge that still does not search has
            # written nothing.
            told = 1
            driver.say(NOT_SEARCHED)
            continue
        break
    try:
        said = json.loads(text[text.index("{"):text.rindex("}") + 1]).get("arrows", [])
    except (ValueError, AttributeError):
        said = []
    for entry in said if isinstance(said, list) else []:
        entry = entry if isinstance(entry, dict) else {}
        to, arrow = entry.get("to"), entry.get("arrow")
        to = memory.by_handle.get(to) if isinstance(to, str) else None
        if to in seen and isinstance(arrow, str) and arrow in ARROWS and made:
            if (to, arrow) not in wrote:
                wrote.append((to, arrow))
        else:
            dropped += 1
    return {"asked": asked, "seen": seen, "wrote": wrote, "searched": made, "told": told, "calls": calls,
            "dropped": dropped, "reply": text, **tokens}


def event_text(event):
    """The text the store would hold of an event, and who said it. Raises
    ValueError, naming the field, where it is not an event."""
    if not isinstance(event, dict):
        raise ValueError("not an object")
    for field in ("scope", "source_ns", "external_id", "profile_id", "media_type", "parser_contract_version"):
        if not isinstance(event.get(field), str) or not event[field]:
            raise ValueError(field)
    actor = event.get("actor")
    if actor is not None and not (isinstance(actor, dict) and isinstance(actor.get("id"), str)):
        raise ValueError("actor")

    def canonical(value):
        return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False)

    content = event.get("content")
    kind = next(iter(content)) if isinstance(content, dict) and len(content) == 1 else None
    said = None
    if kind == "text":
        said = content["text"]
    elif kind == "json":
        said = canonical(content["json"])
    elif kind == "tool_call":
        call = content["tool_call"]
        if (isinstance(call, dict) and isinstance(call.get("tool"), str) and "input" in call
                and isinstance(call.get("output"), str)):
            said = canonical(call["input"]) + "\n" + call["output"]
    if not isinstance(said, str):
        raise ValueError("content")
    return said, (actor or {}).get("id") or "someone"


def also_statements(paths, taken):
    """The text and speaker of every event of the --also files, by a name
    of its file and ID, numbered where that name is another event's, or one
    of `taken`: the names the export's statements go by."""
    text, who = {}, {}
    for path in paths:
        with open(path, encoding="utf-8") as f:
            for number, line in enumerate(f, 1):
                if not line.strip():
                    continue
                try:
                    event = json.loads(line)
                    said, by = event_text(event)
                except ValueError as problem:
                    why = "not JSON" if isinstance(problem, json.JSONDecodeError) else problem
                    sys.exit(f"explore.py: {path}, line {number} is not an event, as `core-memory ingest` "
                             f"takes them: {why}")
                name = key = f"also:{Path(path).name}:{event['external_id']}"
                copy = 1
                while key in text or key in taken:
                    copy += 1
                    key = f"{name}#{copy}"
                text[key] = said
                who[key] = by
    return text, who


def run(records, scope, entries, driver, args, also_text, also_who, out):
    store = recover.Store(records, scope)
    pos = store.pos
    text = {**store.text, **also_text}
    who = {x: (r.get("actor") or {}).get("id") or "someone" for x, r in store.events.items()}
    who.update(also_who)
    also = {k: recover.words(t) for k, t in also_text.items()}

    pairs, whole = recover.spread(entries)
    store.refuse_shared(recover.named_in(pairs, whole))
    far = []
    for p in pairs:
        if p["earlier"] not in pos or p["later"] not in pos:
            continue
        e, l = sorted((p["earlier"], p["later"]), key=lambda x: pos[x])
        if pos[l] - pos[e] > args.window:
            far.append({"id": p["id"], "kind": p.get("kind", "history"), "earlier": e, "later": l,
                        "gap": pos[l] - pos[e], "label": p.get("label")})
    laters = sorted({p["later"] for p in far}, key=lambda x: pos[x])
    w = [f"## {scope}\n"]
    if not far:
        w.append(f"No pair lies more than {args.window} statements apart, so there is nothing to look for.\n")
        return "\n".join(w)

    allowed = args.searches * args.results
    found, sizes = {}, []
    for l in laters:
        memory = Memory(store, l, args.window, also)
        sizes.append(len(memory.docs))
        before = store.ids[max(0, pos[l] - 5):pos[l]]
        user = ("The statements just before it:\n" + "\n".join(f"- {who[x]}: {text[x]}" for x in before)
                + f"\n\nThe new statement, by {who[l]}:\n{text[l]}")
        got = explore(driver, memory, lambda x: text[x][:400], lambda x: who[x], user, args.searches, args.results)
        got["fixed"] = memory.ranked(store.docs[l])
        got["own"] = memory.own
        found[l] = got
        if out:
            out.write(json.dumps({
                "scope": scope, "statement": l, "searches": got["asked"], "reply": got["reply"],
                "arrows": [{"to": to, "arrow": a} for to, a in got["wrote"]], "calls": got["calls"],
                "told_to_search": got["told"], "input_tokens": got["input_tokens"],
                "cached_tokens": got["cached_tokens"], "output_tokens": got["output_tokens"],
            }, ensure_ascii=False) + "\n")
            out.flush()

    def place(p):
        fixed = found[p["later"]]["fixed"]
        return fixed.index(p["earlier"]) + 1 if p["earlier"] in fixed else None

    def given(p):
        return [a for to, a in found[p["later"]]["wrote"] if to == p["earlier"]]

    kinds = [k for k in ("history", "control") if any(p["kind"] == k for p in far)]
    of = {k: [p for p in far if p["kind"] == k] for k in kinds}
    w.append(f"{len(laters)} statements explored, the later one of {len(far)} pairs more than {args.window} "
             f"apart. The memory searched held {min(sizes)} to {max(sizes)} statements, {len(also)} of them "
             f"from --also.\n")
    names = {"history": "Histories", "control": "Controls"}
    w.append("| The earlier statement | " + " | ".join(f"{names[k]} ({len(of[k])})" for k in kinds) + " |")
    w.append("|---|" + "---|" * len(kinds))
    rows = [(f"one search by the statement's own words, in the first {n}",
             lambda p, n=n: (place(p) or n + 1) <= n) for n in sorted({2, args.results, allowed})]
    rows.append(("came up in a search the judge made", lambda p: p["earlier"] in found[p["later"]]["seen"]))
    rows.append(("was given an arrow by the judge", lambda p: bool(given(p))))
    for label, test in rows:
        w.append(f"| {label} | " + " | ".join(str(sum(1 for p in of[k] if test(p))) for k in kinds) + " |")
    w.append("")
    labels = list(dict.fromkeys(p["label"] for p in of.get("history", []) if p["label"]))
    if labels:
        w.append("| Histories labelled | Pairs | Came up in a search the judge made | Given an arrow |")
        w.append("|---|---|---|---|")
        for label in labels:
            mine = [p for p in of["history"] if p["label"] == label]
            w.append(f"| {label} | {len(mine)} | {sum(1 for p in mine if p['earlier'] in found[p['later']]['seen'])} "
                     f"| {sum(1 for p in mine if given(p))} |")
        w.append("")

    by_arrow = collections.Counter(a for p in of.get("history", []) for a in given(p))
    if by_arrow:
        w.append("Arrows to the earlier statement of a history: "
                 + ", ".join(f"{a} {by_arrow[a]}" for a in ARROWS if by_arrow[a]) + ".")

    def named(l, to):
        """What the pairs say of an arrow from `l` to `to`."""
        if to in also:
            return "--also"
        if any(p["later"] == l and p["earlier"] == to for p in of.get("control", [])):
            return "a control"
        if (any(p["later"] == l and p["earlier"] == to for p in of.get("history", []))
                or any(l in h["statements"] and to in h["statements"] for h in whole)):
            return "its history"
        return "not named"

    wrote = [(l, to, a, named(l, to)) for l in laters for to, a in found[l]["wrote"]]
    to = collections.Counter(n for *_, n in wrote)
    w.append(f"Arrows written in all: {len(wrote)}. To a statement of its own history: {to['its history']}. "
             f"To a control: {to['a control']}. To a statement of --also: {to['--also']}. "
             f"To a statement the pairs do not name with it: {to['not named']}.")
    w.append("An arrow to a control or to --also is a wrong arrow. One to a statement the pairs do not name "
             "with it is not judged here: the pairs say what they know of, not all there is.")
    searched = collections.Counter(s["arrow"] for l in laters for s in found[l]["asked"])
    w.append("Searches made: " + (", ".join(f"{a} {searched[a]}" for a in ARROWS if searched[a]) or "none") + ".")
    w.append(f"Told to search before its answer was taken: {sum(found[l]['told'] for l in laters)} statements. "
             f"Never searched: {sum(1 for l in laters if not found[l]['searched'])}.")
    w.append(f"Arrows not taken, to a statement no search returned or not one of the six: "
             f"{sum(found[l]['dropped'] for l in laters)}.")

    # What a history says it undid, and what only looks undone, where an
    # explored statement of that history could have found it.
    undone, stands = [], []
    for h in whole:
        reach = [l for l in laters if l in h["statements"]]
        for kept, named in ((undone, h["undone"]), (stands, h["stands"])):
            kept.extend(u for u in named if any(u in found[l]["own"] for l in reach))
    if undone or stands:
        ended = {to for _, to, a, _ in wrote if a in ENDS}
        w.append(f"Undone statements an explored statement of their history could reach: {len(undone)}. "
                 f"Ended by an arrow: {sum(1 for u in undone if u in ended)}.")
        w.append(f"Statements that only look undone, in the same reach: {len(stands)}. "
                 f"Ended by an arrow, wrongly: {sum(1 for u in stands if u in ended)}.")
    calls = sum(found[l]["calls"] for l in laters)
    tin, tc, tout = (sum(found[l][k] for l in laters) for k in ("input_tokens", "cached_tokens", "output_tokens"))
    w.append(f"\n{calls} calls, {tin} input tokens ({tc} of them read from a cache), {tout} output tokens: "
             f"for each statement, {calls / len(laters):.1f} calls and {tin // len(laters)} input tokens.\n")

    w.append("### Each pair\n")
    w.append("| Pair | Kind | Apart | Place in one search by its own words | Came up | Arrow |")
    w.append("|---|---|---|---|---|---|")
    for p in far:
        up = "yes" if p["earlier"] in found[p["later"]]["seen"] else "no"
        w.append(f"| {p['id']} | {p['kind']} | {p['gap']} | {place(p) or 'not found'} | {up} | "
                 f"{', '.join(given(p)) or 'none'} |")
    w.append("\n### Every arrow written\n")
    w.extend(f"- {l} {a} {to} ({n})" for l, to, a, n in wrote)
    if not wrote:
        w.append("None.")
    return "\n".join(w) + "\n"


def main():
    ap = argparse.ArgumentParser(usage=__doc__)
    ap.add_argument("export")
    ap.add_argument("--model")
    ap.add_argument("--driver")
    ap.add_argument("--effort", default="medium")
    ap.add_argument("--cases")
    ap.add_argument("--pairs")
    ap.add_argument("--journal")
    ap.add_argument("--also", nargs="*", default=[])
    ap.add_argument("--window", type=int, default=48)
    ap.add_argument("--searches", type=int, default=6)
    ap.add_argument("--results", type=int, default=8)
    ap.add_argument("--out")
    args = ap.parse_args()
    if sum(map(bool, (args.cases, args.pairs, args.journal))) != 1:
        sys.exit("explore.py: give --cases, --journal or --pairs, one of them")
    if not args.model:
        sys.exit("explore.py: give --model, the model that judges")
    if args.searches < 1 or args.results < 1 or args.window < 0:
        sys.exit("explore.py: --searches and --results are 1 or more, and --window 0 or more")
    records = recover.read_export(args.export)
    if args.cases:
        entries = recover.cases_pairs(args.cases)
    elif args.journal:
        entries = recover.journal_pairs(args.journal)
    else:
        with open(args.pairs, encoding="utf-8") as f:
            entries = json.load(f)
    if args.driver:
        made = getattr(load(args.driver, "driver"), "Driver", None)
        if made is None:
            sys.exit(f"explore.py: {args.driver} defines no `Driver`")
        missing = [m for m in ("begin", "turn", "results", "say") if not callable(getattr(made, m, None))]
        if missing:
            sys.exit(f"explore.py: the Driver of {args.driver} has no {', '.join(missing)}")
    else:
        made = Anthropic
    driver = made(args.model, args.effort)
    scopes = sorted({r["key"]["scope"] for r in records if r["record_kind"] == "event"})
    own = {name for scope in scopes for name in recover.Store(records, scope).ids}
    also_text, also_who = also_statements(args.also, own)
    print("# A judge that searches\n")
    print(f"Model {args.model}" + (f", through {Path(args.driver).name}" if args.driver else "")
          + f". Up to {args.searches} searches of {args.results} statements for each new statement. A judge's "
            f"window is taken as {args.window}.\n")
    out = open(args.out, "w", encoding="utf-8") if args.out else None
    try:
        for scope in scopes:
            print(run(records, scope, [dict(e) for e in entries], driver, args, also_text, also_who, out))
    finally:
        if out:
            out.close()


if __name__ == "__main__":
    main()
