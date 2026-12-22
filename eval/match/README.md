# A question of statements

`sem_match` has a model say of each statement whether it answers a
question with yes. This asks whether it says so of the right ones, and what
that costs. `sem_extract` has it point out the words of a statement that
answer a question, and this asks whether they are the right ones.

`questions.toml` holds nine questions of the working log in
[`../trace/journal.toml`](../trace/journal.toml), 152 statements written
for these tests, with the statements that answer each. They were written
from the text alone, before any model was asked. A statement two careful
readers could disagree about is listed as such, and any answer to it is let
be.

`words.toml` holds nine more for `sem_extract`, written the same way, with
the words that answer each. An answer is right if it holds the words it
must and nothing beyond the ones it may. It is counted apart where the
statement does give an answer and it was cut another way, and wrong where
the statement gives none.

Each question is asked of the whole log, eight calls of a model for each,
72 in all for either file. To run it, make an empty database and a
`core-memory.toml` with a `[matcher]` (see
[Asking a question of statements](../../docs/guide.md#asking-a-question-of-statements)),
then:

```bash
export CORE_MEMORY_DATABASE_URL=postgresql://…
python3 eval/trace/journal_to_events.py eval/trace/journal.toml journal events.jsonl
core-memory migrate
core-memory scope add journal --workspace eval
core-memory scope allow journal --binding <the matcher's binding>
core-memory ingest --input events.jsonl
python3 eval/match/ask.py eval/match/questions.toml eval/trace/journal.toml core-memory core-memory.toml
python3 eval/match/ask.py eval/match/words.toml eval/trace/journal.toml core-memory core-memory.toml
```

It prints, for each question, how many of its statements were found, which
were missed, which were wrong, and the calls and tokens the provider
counted. The store keeps every answer, so a second run costs nothing and
says the same. To ask again, use a new database.

## What the runs came to

### `questions.toml`

One run each, December 2026, with two sizes of one hosted model. The
smaller costs $0.20 for a million tokens in and $1.25 for a million out,
the larger $0.75 and $4.50:

| Question | Smaller: found | wrong | unsure | Larger: found | wrong | unsure |
|---|---|---|---|---|---|---|
| `checkout-problem` | 1 of 2 | 0 | 1 | 1 of 2 | 1 | 0 |
| `money-out` | 6 of 6 | 3 | 1 | 6 of 6 | 2 | 0 |
| `rules` | 3 of 3 | 3 | 1 | 2 of 3 | 6 | 0 |
| `assumption-wrong` | 1 of 3 | 1 | 1 | 3 of 3 | 9 | 1 |
| `asks` | 12 of 12 | 1 | 0 | 12 of 12 | 1 | 0 |
| `no-shows` | 5 of 5 | 1 | 1 | 5 of 5 | 5 | 0 |
| `authority` | 2 of 2 | 0 | 0 | 2 of 2 | 3 | 0 |
| `machine-broken` | 1 of 1 | 0 | 2 | 1 of 1 | 1 | 1 |
| `nothing` | none to find | 0 | 0 | none to find | 0 | 0 |
| in all | 31 of 34 | 9 | 7 | 32 of 34 | 28 | 2 |

Each run made 72 calls, with 96,551 tokens in and about 13,300 out: 3.6
cents for the smaller and 13.2 for the larger, or 0.4 and 1.5 cents for a
question of 152 statements. Each question took about four seconds.

Read it as a filter that finds most of what it is asked for and lets some
through that it should not. A larger model is not a safer choice by
itself: here it found one statement more, gave three times as many that it
should not have, and seldom said that it was unsure. Neither did well at
`assumption-wrong`, the question that asks for the most judgment. One run
of each is not enough to rank two models that are close, so try the one
you mean to use. The expected answers were not changed after the runs.

### `words.toml`

One run, December 2026, with the smaller of the two. "With more" is an
answer that holds the right words in a longer run than asked for, most
often the whole sentence:

| Question | Right | with more | missed | Words where there is no answer |
|---|---|---|---|---|
| `cost` | 4 of 6 | 2 | 0 | 6 |
| `person` | 3 of 4 | 1 | 0 | 11 |
| `boat` | 5 of 7 | 0 | 2 | 0 |
| `deadline` | 2 of 5 | 2 | 1 | 13 |
| `cause` | 1 of 4 | 3 | 0 | 21 |
| `no-show-share` | 0 of 4 | 3 | 1 | 1 |
| `capacity` | 1 of 1 | 0 | 0 | 3 |
| `where` | 1 of 5 | 4 | 0 | 9 |
| `nothing` | none to find | 0 | 0 | 0 |
| in all | 17 of 36 | 15 | 4 | 64 |

It made 72 calls, with 100,143 tokens in and 14,097 out: 3.8 cents, or 0.4
for a question of 152 statements, in four to six seconds each. One more
answer was not in its statement and was thrown away.

This is weaker than `sem_match`. The model pointed at 32 of the 36
statements that answer, and also gave words of 64 that do not, so two of
every three values it gave were no answer. It did well where the question
names one plain thing (`boat`) and where nothing answers (`nothing`), and
badly where a statement holds something of the right kind that is no
answer: a "him" for a name, any day for a deadline. Ask it of statements
that are likely to answer, and read what it gives beside the statement. The
expected answers were not changed after the run.
