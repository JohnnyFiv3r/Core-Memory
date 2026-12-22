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
the statement gives none. `words-check.toml` holds another nine of the same
kind, kept back while the instructions were being changed.

Each question is asked of the whole log, eight calls of a model for each,
72 in all for each file. To run it, make an empty database and a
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
python3 eval/match/ask.py eval/match/words-check.toml eval/trace/journal.toml core-memory core-memory.toml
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

### `words.toml` and `words-check.toml`

One run each, December 2026, with the smaller of the two, before and after
the instructions for `sem_extract` were rewritten. "With more" is an answer
that holds the right words in a longer run than asked for, most often the
whole sentence. The instructions were worked on with these nine:

| `words.toml` | Right: before | after | with more: before | after | missed: before | after | Words where there is no answer: before | after |
|---|---|---|---|---|---|---|---|---|
| `cost` | 4 of 6 | 6 | 2 | 0 | 0 | 0 | 6 | 0 |
| `person` | 3 of 4 | 4 | 1 | 0 | 0 | 0 | 11 | 2 |
| `boat` | 5 of 7 | 6 | 0 | 0 | 2 | 1 | 0 | 0 |
| `deadline` | 2 of 5 | 4 | 2 | 0 | 1 | 1 | 13 | 1 |
| `cause` | 1 of 4 | 1 | 3 | 2 | 0 | 1 | 21 | 4 |
| `no-show-share` | 0 of 4 | 2 | 3 | 0 | 1 | 2 | 1 | 0 |
| `capacity` | 1 of 1 | 1 | 0 | 0 | 0 | 0 | 3 | 0 |
| `where` | 1 of 5 | 2 | 4 | 2 | 0 | 1 | 9 | 5 |
| `nothing` | none to find | | 0 | 0 | 0 | 0 | 0 | 0 |
| in all | 17 of 36 | 26 | 15 | 4 | 4 | 6 | 64 | 12 |

And these nine, written before the work began, were asked once, after it:

| `words-check.toml` | Right: before | after | with more: before | after | missed: before | after | Words where there is no answer: before | after |
|---|---|---|---|---|---|---|---|---|
| `work` | 0 of 2 | 2 | 2 | 0 | 0 | 0 | 14 | 1 |
| `bookings` | 1 of 5 | 2 | 4 | 2 | 0 | 1 | 4 | 0 |
| `given-up` | 1 of 4 | 2 | 3 | 2 | 0 | 0 | 13 | 1 |
| `comes` | 2 of 4 | 3 | 1 | 1 | 1 | 0 | 22 | 1 |
| `payments` | 2 of 3 | 2 | 1 | 1 | 0 | 0 | 0 | 0 |
| `remind` | 0 of 3 | 2 | 3 | 1 | 0 | 0 | 16 | 2 |
| `seats-left` | 0 of 2 | 1 | 2 | 1 | 0 | 0 | 2 | 1 |
| `reason` | 0 of 8 | 2 | 7 | 3 | 1 | 3 | 25 | 3 |
| `stolen` | none to find | | 0 | 0 | 0 | 0 | 5 | 0 |
| in all | 6 of 31 | 16 | 23 | 11 | 2 | 4 | 101 | 9 |

Over the eighteen, words where there is no answer fell from 165 to 21, and
answers cut just right rose from 23 to 42 of 67. It misses a few more than
it did, 10 where it was 6. A run costs 5.2 cents where it was 3.8, as the
instructions are longer and so is each reply: 120,231 tokens in and about
22,600 out, or 0.6 cents and seven seconds for a question of 152
statements.

What made the difference is that the model says of each statement whether
it answers before it gives any words. With the same rules and no such step
it gave words of 34 statements that hold no answer on `person`, `deadline`,
`cause` and `where`, and of 12 with it. With the step, and `words` left out
after a no instead of null, it gave them of 11, and missed 7 answers of 18
where it had missed 3. Those were one run each.

After these runs two fields of the reply were renamed, so that a provider
that writes fields in the order of the schema writes them in the order
asked for. On those four questions the renamed reply gave 9 right, 4 with
more, 5 missed and 12 words where there is no answer. The run in the table
gave 11, 4, 3 and 12. The other fourteen were not asked again.

Use it where the question names one plain thing: an amount, a name, a day,
how long. It is still weak where an answer is a clause (`cause`, `reason`)
or a place (`where`), so read those beside the statement. The expected
answers were not changed after any run. `words-check.toml` has now been
seen: a further change to the instructions needs new questions to be
checked with.
