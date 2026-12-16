# Recovering a history

Search finds a statement that resembles a question. It does not find what
that statement changed, what prompted it or what became of it, unless those
happen to use the same words. A judge's arrows are for that: from one
statement of a history, the others should come back with it.

This test asks whether they do, and whether what can be done with no judge
would have done as well. It makes no model call and needs no database: it
reads the export of a store a judge has already read.

A second script beside it does call a model. It asks what a judge finds
when it may search older memory for what led to a statement:
[a judge that searches](#a-judge-that-searches).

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
it no longer holds. A judged store can say so, by the engine's own rule: an
arrow that ends the statement points at it, even if the statement that arrow
runs from has since been erased; its source sent a later version; or a
dispute is open on it, which it is only while both sides are live and
neither is ended.

Where a history names the statements it undid (`undone`) and those that
only look undone (`stands`: a rule is still the rule after an exception is
made to it), the report counts both: the undone statements the store marks,
and the standing ones it marks wrongly. Search has no column there, because
it has no answer.

## The working log

[journal.toml](journal.toml) is a log written for this test: the owner of a
small boat-trip business and her assistant, 152 statements over seven
sittings in three weeks. It names 17 histories (nine of them further apart
than a judge's window reaches as shipped, and six of three or more
statements), seven statements that a history undid and three that only look
undone, and eight pairs of lookalikes: a shared word, name, date or number
and nothing else.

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

Where several events of a scope share an `external_id` (two sources, or two
versions of one record), name each `<source_ns>::<external_id>`, with
`@<revision>` when it has one. A pair that names the shared ID alone is
refused, with the names to choose from.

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
search for its text returned, best first. An ID listed twice counts once,
at its first place.

```json
{"msg-311": ["msg-300", "msg-104"], "msg-104": ["msg-12"]}
```

`--budgets 3,5,10` sets how many statements each way is allowed, and
`--bands 5,48` where the table by distance is cut. 48 is how many
statements a judge is shown beside a new one for being near it, unless set
otherwise. A pair further apart is not shown together on that account,
though a read can still show both, as when a source names one in the other.

```bash
python3 -I eval/trace/test_recover.py     # its own checks, on a synthetic export
```

## A judge that searches

A judge relates what it is shown together, and it is shown what is near.
What led to a statement may lie further back than that, and seldom in the
same words, so one search by the statement's words does not reach it
either. `explore.py` asks what a judge finds when it looks for itself.

For the later statement of every pair more than a window apart, a model is
shown that statement and the five before it, and may search everything
older a set number of times. It is held to looking for causes, by the arrow
it would write:

- **It must search.** It may write an arrow only to a statement a search of
  its own returned. An answer with no search behind it is asked for once
  more, and a judge that still has not searched has written nothing.
- **Each search is for one arrow.** A search takes the arrow the judge is
  looking to write and the earlier statement it supposes is at the other
  end of it, written out as its speaker would have said it then. For "the
  server is on a larger machine now", a `cause-by` search is "the nightly
  job ran out of memory again". The supposed statement's words are what is
  searched by, with the word ranking `recover.py` uses.
- **Only six arrows can be written**, those by which an earlier statement
  leads to a later one, named from the later statement's side: `cause-by`,
  `result-of`, `enabled-by`, `implem`, `repl` and `withdraws`
  ([the arrows](../../docs/architecture.md#the-arrows)). A statement that
  is only about the same subject has no arrow it could be given.

What is searched is the export's statements more than a window before the
new one, with those of every `--also` file: events, as `core-memory ingest`
takes them, of material that has nothing to do with the export, to stand
for a store of real size. Text, JSON and tool calls are all searched, as
the store would hold them, and a line that is not an event as the contract
has it stops the run. What depends on a config is not checked: that the
profile exists, which content it takes and how large an event may be. An
arrow to one of those events is a wrong arrow, and so is one to a control's
earlier statement.

With an Anthropic API key in `CORE_MEMORY_ANTHROPIC_KEY` and the SDK
installed (`pip install anthropic`), on the working log with the hard cases
as the unrelated material:

```bash
python3 -I eval/adversarial/cases_to_events.py eval/adversarial/cases.toml cases cases-events.jsonl
python3 -I eval/trace/explore.py export.jsonl --journal eval/trace/journal.toml \
    --model claude-sonnet-5-5 --also cases-events.jsonl --out details.jsonl
```

Only the export's statements are used, so no judge need have read the
store. `--cases` and `--pairs` are as for `recover.py`.

The report sets the judge beside one search by the new statement's own
words: in its first 2, its first `--results` and its first `--searches`
times `--results` statements. The last is the most the judge could be shown,
not what it was shown, so a judge that searched less saw fewer than that
row allows. The report counts the earlier statements that this search and
the judge's searches brought up and those the judge gave an arrow, by which
arrow; the arrows to controls and to `--also`; the searches made for each
arrow; what the judge ended of what a history undid; and the calls and
tokens it took. Only IDs and counts are printed. `--out` keeps each
statement's searches and reply, and those repeat words of the source: keep
that file where the export is kept.

An arrow to a statement the pairs do not name with it is listed and not
judged. The pairs say what their writer knew of, and a statement can follow
from more than one.

A pair of `--pairs` may carry a `"label"`, your own word for the kind of
history it is, and histories are then counted by label as well:

```json
[{"id": "lease", "earlier": "msg-104", "later": "msg-311", "label": "outcome"}]
```

That matters on real talk, where much of what recurs is a thing said again
or enlarged on. None of the six arrows is for that, and a judge held to
causes is right to leave it.

`--searches 6` and `--results 8` set how many searches a statement is
allowed and how many statements one returns, and `--window 48` how far
apart a pair must lie. `--effort medium` is passed to the model.

A search ranks a statement by all of its text and shows the judge the
first 400 characters of it. Where what led to the new statement is said
further in, the judge cannot read it, and the report says how many of the
statements searched are longer than that. `--shown` sets the number, and
`--shown 0` shows each statement whole, at the price of its length for
every search that returns it.

A model of another provider is called through a file of your own, given
with `--driver`. It defines `Driver`, with the four methods of the
`Anthropic` class in `explore.py`: begin a conversation, take one turn,
answer the searches of that turn, and say something more.

```bash
python3 -I eval/trace/explore.py export.jsonl --pairs pairs.json --model your-model --driver your_driver.py
python3 -I eval/trace/test_explore.py     # its own checks, with a scripted judge and no model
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
- **The judge that searches is a script, not the engine.** The engine's
  judge is shown what code chose, by time, by open disputes and by what a
  source names. It may be called more than once for a statement, to repair
  a reply that broke the rules or to check an arrow before it is written.
  Nothing in the engine searches for it or lets it search.
- **It is tried only where a pair says to look.** The statements explored
  are the later ones of far pairs and far controls. What a searching judge
  would write for the many statements with nothing behind them, and what
  that would cost on every statement of a store, is not measured.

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

From each history's last statement, at 10 allowed, every earlier one came
back in 15 of the 17 by search, and by the arrows in 8 with the window at 48
and 16 with it at 200. Those counts take in the eleven histories of two
statements, which the script no longer counts as whole. Of the six of three
or more, search brings back 5. The arrows were not recounted for the six,
and what no longer stands (below) was counted before the script took a
dispute with an ended statement as closed: the exports of the two runs are
not kept in this repository.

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

**2026-12-03, a judge that searches, on the working log.** One run of
`explore.py` with `claude-sonnet-5-5`, six searches of eight statements
allowed, and the hard cases' 195 statements added as unrelated material.
It explored 15 statements: the later one of each of the 11 pairs more than
48 apart and of the 4 controls that far apart. 39 calls, 98,124 input
tokens (50,587 of them read from a cache) and 5,362 output: about $0.17,
or a cent a statement.

| The earlier statement | Histories (11) | Controls (4) |
|---|---|---|
| one search by the statement's own words, in the first 2 | 11 | 1 |
| one search by the statement's own words, in the first 8 | 11 | 3 |
| one search by the statement's own words, in the first 48 | 11 | 4 |
| came up in a search the judge made | 11 | 2 |
| was given an arrow by the judge | 10 | 0 |

- **It joined the far histories and nothing wrong.** Ten of the 11 earlier
  statements got an arrow: `result-of` four, `cause-by` three, `repl` two
  and `implem` one. No control got one, and none of the 195 unrelated
  statements did. The eleventh history ends "Putting the dolphin line back
  was right." The judge found the request to put it back and the reply that
  it was done, and wrote its arrow to the reply.
- **It wrote six more arrows, each of one matter by our reading.** The
  pairs name one earlier statement for each later one, and these go to
  another statement of the same exchange: the broker's answer back to "that
  one needs the broker", the dropped checkout back to the hosted page
  allowing one line of text.
- **It searched as told.** Every statement was searched for before it was
  answered, and no answer had to be sent back for want of a search. 49
  searches, three a statement as a rule and made in one go: `cause-by` 17,
  `implem` 12, `result-of` 10, `repl` 8, `enabled-by` 1, `withdraws` 1.
  They were supposed statements and not the new statement's words. For
  "June closed at 4.2 percent no-shows", an `implem` search for "We need to
  get no-shows down to 5 percent this season" brought back the season's
  goal first.
- **It ended two of the three undone statements within its reach**, the
  checkout decision and the refit quote, both by `repl`. The third is a
  guess the logs refuted, and none of the six arrows is for a refutation.
  It also ended the refund rule for its weather exception, as the judge
  shown the whole log did.
- **This log cannot show what the searching is for.** Its far histories
  share their words: one search by the later statement's own words brings
  back all 11 in its first two. What the judge added here is the decision.
  That same search puts three of the four lookalikes in its first eight,
  and the judge gave none of them an arrow. Whether it finds what such a
  search does not has to be measured on talk where what led to a statement
  is not in its words.
- **One run is one run.** A run before it, whose searches took loose words
  and not a supposed statement, gave all 11 an arrow and no wrong one.

**2026-12-16, what was done with these.** The engine was not made to show
a judge what a search finds. A search brings a judge only what a caller's
own search would have brought back, so it adds no history a recall could
not already reach, and `explore.py` stays a measurement. What changed
instead: a recall gives what a judge said beside a match and never in
place of it, a judge's window keeps its start from one read to the next,
and an arrow that would end a statement is checked later, when the check
can be shown what was said meanwhile. Every figure above was measured
before those changes.
