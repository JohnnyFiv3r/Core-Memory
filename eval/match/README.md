# A question of statements

`sem_match` has a model say of each statement whether it answers a
question with yes. This asks whether it says so of the right ones, and what
that costs.

`questions.toml` holds nine questions of the working log in
[`../trace/journal.toml`](../trace/journal.toml), 152 statements written
for these tests, with the statements that answer each. They were written
from the text alone, before any model was asked. A statement two careful
readers could disagree about is listed as such, and any answer to it is let
be.

Each question is asked of the whole log, eight calls of a model for each,
72 in all. To run it, make an empty database and a `core-memory.toml` with
a `[matcher]` (see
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
```

It prints, for each question, how many of its statements were found, which
were missed, which were wrong, and the calls and tokens the provider
counted. The store keeps every answer, so a second run costs nothing and
says the same. To ask again, use a new database.

## What a run came to

One run, December 2026, with a small hosted model at $0.20 for a million
tokens in and $1.25 for a million out:

| Question | Found | Wrong | Unsure |
|---|---|---|---|
| `checkout-problem` | 1 of 2 | 0 | 1 |
| `money-out` | 6 of 6 | 3 | 1 |
| `rules` | 3 of 3 | 3 | 1 |
| `assumption-wrong` | 1 of 3 | 1 | 1 |
| `asks` | 12 of 12 | 1 | 0 |
| `no-shows` | 5 of 5 | 1 | 1 |
| `authority` | 2 of 2 | 0 | 0 |
| `machine-broken` | 1 of 1 | 0 | 2 |
| `nothing` | none to find | 0 | 0 |
| in all | 31 of 34 | 9 | 7 |

72 calls, 96,551 tokens in and 13,327 out: 3.6 cents, or 0.4 cents for a
question of 152 statements. Each question took about four seconds.

Read it as a filter that finds most of what it is asked for and lets some
through that it should not. It did worst at `assumption-wrong`, the
question that asks for the most judgment. The expected answers were not
changed after the run.
