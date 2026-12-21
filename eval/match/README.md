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
