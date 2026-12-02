# Recovering a history

Search finds a statement that resembles a question. It does not find what
that statement changed, what prompted it or what became of it, unless those
happen to use the same words. A judge's arrows are for that: from one
statement of a history, the others should come back with it.

This test asks whether they do, and whether what can be done with no judge
would have done as well. It makes no model call and needs no database: it
reads the export of a store a judge has already read.

## What it asks

A history here is the smallest one, two statements: a later one that
changes, settles, carries out or reports on an earlier one. Starting from
one of the two, is the other brought back?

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

## Running it

On the [hard cases](../adversarial/), after a run of them:

```bash
python3 -I eval/trace/recover.py "$out/export.jsonl" --cases eval/adversarial/cases.toml
```

The pairs a case expects to be related are the histories, and those it
expects not to be are the controls.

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

- **Two statements are not a whole history.** A history of five statements
  is recovered when all five come back. This counts pairs.
- **It is as good as its pairs.** Ours were written to mislead a judge, in
  short threads, so most of their pairs are a few statements apart, where
  nearness does well by construction.
- **The search here is by words.** A search by meaning may do better. Use
  `--hits`.
- **The query flatters the search.** A statement's whole text holds more of
  the right words than a person's question about it would.
- **It does not ask what the arrows say.** A pair counts as brought back
  whichever arrow joins it, and whether an ended statement is marked as
  ended is scored by the [hard cases](../adversarial/), not here.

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
