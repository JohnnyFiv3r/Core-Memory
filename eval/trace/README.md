# Recovering a history

Search finds a statement that resembles a question. It does not find what
that statement changed, what prompted it or what became of it, unless those
happen to use the same words. A judge's arrows are for that: from one
statement of a history, the others should come back with it.

This test asks whether they do, and whether what can be done with no judge
would have done as well. It makes no model call and needs no database: it
reads the export of a store a judge has already read.

## What it asks

A history is counted first pair by pair: a later statement that changes,
settles, carries out or reports on an earlier one. Starting from one of the
two, is the other brought back?

| Way | What it returns | Needs a judge |
|---|---|---|
| Search | the statements whose words are most like the starting one's | no |
| Near in time | the statements just before it, or just after | no |
| Search and near | the two taken in turn, nearest first | no |
| Arrows | the statements the judge related to it, one step away, then two | yes |
| Arrows, then search and near | the arrows' statements, filled up from the other two in turn | yes |

Each way is allowed the same number of statements, so none wins by
returning more. Looking back from the later statement, each returns earlier
statements only; looking forward from the earlier one, later ones only.

The first three are what the arrows have to beat. Searching, and taking
the messages just before, is the obvious thing to do without a judge, and
it costs nothing. The last is how a caller uses the engine.

A control is two statements that should not be related. An arrow between
them is a wrong arrow. Reaching one from the other in two steps is counted
apart, since both may be related to a third.

A history of three or more statements is also counted **whole**: from its
last statement, does every earlier one come back?

### What no longer stands

Bringing a statement back is half of a history. The other half is knowing
that it was undone: a decision dropped, a figure revised, a guess refuted.
A search returns such a statement like any other, with nothing to say that
it no longer holds. A judged store can say so: an arrow that ends the
statement points at it, or a dispute is open on it.

Where a history names the statements it undid (`undone`) and those that
only look undone (`stands`: a rule is still the rule after an exception is
made to it), the report counts both: the undone statements the store marks,
and the standing ones it marks wrongly. Search has no column there, because
it has no answer.

## The working log

[journal.toml](journal.toml) is a log written for this test: the owner of a
small boat-trip business and her assistant, 152 statements over seven
sittings in three weeks. It names 17 histories, nine of them further apart
than one read of a judge shows together, seven statements that a history
undid and three that only look undone, and eight pairs of lookalikes: a
shared word, name, date or number and nothing else.

The hard cases are short threads written to mislead. The log is the other
kind of material: ordinary work, where what matters is a decision made in
one sitting and dropped three sittings later.

## Running it

On the [hard cases](../adversarial/), after a run of them:

```bash
python3 -I eval/trace/recover.py "$out/export.jsonl" --cases eval/adversarial/cases.toml
```

The pairs a case expects to be related are the histories, and those it
expects not to be are the controls.

On the working log, feed it to a scope whose judge is set up (the
[smoke test's config](../locomo-smoke/) is what the results below used),
let the judge read it, and export:

```bash
python3 -I eval/trace/journal_to_events.py eval/trace/journal.toml log events.jsonl
core-memory scope add log --workspace log
core-memory scope allow log --binding reader
core-memory ingest --input events.jsonl
core-memory read run          # again, until nothing is owed
core-memory export --scope log > export.jsonl
python3 -I eval/trace/recover.py export.jsonl --journal eval/trace/journal.toml
```

That calls live models and costs about what the results below say.

On your own material, export a scope a judge has read and list the pairs
by the `external_id` your source gave each statement:

```bash
core-memory export --scope acme > export.jsonl
python3 -I eval/trace/recover.py export.jsonl --pairs pairs.json
```

```json
[
  {"id": "lease", "earlier": "msg-104", "later": "msg-311"},
  {"id": "not-the-same-trip", "earlier": "msg-88", "later": "msg-290", "kind": "control"}
]
```

A history of more than two statements can be given whole, in order, with
what it undid:

```json
[{"id": "checkout", "statements": ["msg-3", "msg-71", "msg-137"], "undone": ["msg-3"]}]
```

Write the pairs before looking at what the judge said, from the text
alone. A pair found by reading the arrows only shows that the arrows hold
what they hold.

The search is a standard word ranking (BM25, with light stemming) computed
from the export's own text, with the starting statement's whole text as the
query. To measure against a real search, by meaning included, give its
results with `--hits`: for each starting statement, the `external_id`s a
search for its text returned, best first.

```json
{"msg-311": ["msg-300", "msg-104"], "msg-104": ["msg-12"]}
```

`--budgets 3,5,10` sets how many statements each way is allowed, and
`--bands 5,48` where the table by distance is cut. 48 is how many
statements a judge is shown beside a new one unless set otherwise, so a
pair further apart than that is one no single read was shown together.

```bash
python3 -I eval/trace/test_recover.py     # its own checks, on a synthetic export
```

## What it does not say

- **It is as good as its pairs.** The hard cases were written to mislead a
  judge, in short threads, so most of their pairs are a few statements
  apart, where nearness does well by construction.
- **The working log is a best case for search.** We wrote it, and it is
  tidy: each matter has its own words and comes up a handful of times. Real
  talk returns to the same few subjects again and again and leaves much
  unsaid, and a search does worse there.
- **One run is one run.** A judge's answers differ from run to run. The two
  runs of the log below joined 113 and 143 pairs of statements and agree on
  94.
- **The search here is by words.** A search by meaning may do better. Use
  `--hits`.
- **The query flatters the search.** A statement's whole text holds more of
  the right words than a person's question about it would.
- **It does not ask what the arrows say.** A pair counts as brought back
  whichever arrow joins it. Whether an undone statement is marked is
  counted only where a history names it, and the [hard cases](../adversarial/)
  score it case by case.

## What it has found

**2026-12-02, the released build on the hard cases.** One run already made
for another test, so nothing was spent. 226 statements, 106 arrows, 40
histories and 6 controls.

Looking back from the later statement, the earlier one was brought back, of
40:

| Statements allowed | Search | Near in time | Search and near | Arrows | Arrows, then search and near |
|---|---|---|---|---|---|
| 3 | 22 | 28 | 32 | 38 | 40 |
| 5 | 24 | 31 | 34 | 38 | 40 |
| 10 | 26 | 33 | 37 | 38 | 40 |

By how far apart the two are, at 10 allowed:

| Statements apart | Histories | Search | Near in time | Search and near | Arrows | Arrows, then search and near |
|---|---|---|---|---|---|---|
| 1 to 5 | 31 | 19 | 31 | 31 | 29 | 31 |
| 6 to 48 | 9 | 7 | 2 | 6 | 9 | 9 |

- **The arrows lead most where little is allowed.** With three statements
  allowed, the best that needs no judge brings back 32 of 40, the arrows
  38, and the arrows filled up from the other two all 40. With ten allowed
  the lead is three.
- **Close together, nearness is enough.** All 31 pairs within five
  statements come back by taking the statements just before, and the arrows
  miss two of them.
- **Further apart, only the arrows hold.** Of the nine pairs six or more
  apart, nearness brings back two, search seven and the two in turn six.
  The arrows bring back all nine.
- **No arrow joins a control.** One of the six is reached in two steps,
  through a third.
- **These cases cannot show reach.** None of their pairs is more than 48
  apart. Whether a history is recovered across sessions has to be measured
  on longer material.

**2026-12-02, the released build on the working log.** Two runs: one with
the judge's window as shipped, the nearest 48 memories, and one with
`max_window_beads = 200`, which for this log is all of it. The judge was
`claude-opus-5-5` and the reader `claude-haiku-5-5`. The runs cost $0.61
and $1.12.

Looking back from the later statement, the earlier one was brought back, of
23. The first three columns need no judge and are the same for both runs:

| Statements allowed | Search | Near in time | Search and near | Arrows, window 48 | Arrows, window 200 |
|---|---|---|---|---|---|
| 3 | 21 | 3 | 18 | 12 | 21 |
| 5 | 21 | 3 | 20 | 13 | 22 |
| 10 | 22 | 5 | 22 | 13 | 22 |

By how far apart the two are, at 10 allowed:

| Statements apart | Pairs | Search | Near in time | Search and near | Arrows, window 48 | Arrows, window 200 |
|---|---|---|---|---|---|---|
| 1 to 5 | 3 | 2 | 3 | 3 | 3 | 2 |
| 6 to 48 | 9 | 9 | 2 | 8 | 9 | 9 |
| more than 48 | 11 | 11 | 0 | 11 | 1 | 11 |

Whole histories, of 17, at 10 allowed: search 15, the arrows 8 with the
window at 48 and 16 with it at 200.

What no longer stands:

| | Window 48 | Window 200 |
|---|---|---|
| Undone statements the store marks, of 7 | 4 | 7 |
| Standing statements it marks wrongly, of 3 | 0 | 1 |
| Controls an arrow joins, of 8 | 0 | 0 |

- **On a tidy log a search finds the history with no judge.** 21 of 23 with
  three statements allowed, and all 23 when the word ranking is fused with
  a small embedding model's (`--hits`). The arrows have nothing to add to
  finding here. On the hard cases above they do.
- **What the judge adds here is what no longer stands.** Seven statements
  of the log were undone: a decision dropped, a figure revised, a deadline
  moved, a guess refuted, a hold lifted, a fault fixed, a slip corrected. A
  search returns each as if it held. The store marks four of them with the
  window as shipped and all seven when shown the whole log.
- **The judge relates what it is shown together, and only that.** Every
  pair within its window came back along the arrows, 12 of 12. Of the 11
  further apart, one did. The three undone statements it missed are all in
  those: the store still holds a checkout decision as current that the log
  dropped 134 statements later.
- **Shown the whole log, it related the far pairs and joined nothing
  wrong.** All 11 got an arrow, and so did 26 other pairs more than 48
  apart, each of one matter by our reading. No lookalike was joined in
  either run.
- **Shown more, it ended one statement it should not have.** A rule (no
  refund inside 24 hours) was marked as replaced by the exception later
  made to it for weather, which says that everything else stays as it was.
  The log's other exception, to a rule about Sunday emails, was left
  standing in both runs.
- **A question and its answer, one apart, got no arrow of their own** in
  either run. Nearness brings the answer back.
- **Showing everything is not how a far history should be reached.** It
  cost 1.8 times as much on a log this small, and a larger store has no
  window that holds all of it. A search finds these far statements at once.
  What is missing is to show the judge what a search finds, beside what is
  near.
