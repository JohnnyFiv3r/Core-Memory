---
name: recall
description: Look up what was said in earlier Claude Code sessions, kept word for word in Core Memory. Use when the user refers to earlier work that is not in this conversation, asks what was decided or why, or before redoing an investigation that may already have been done. Not for what this conversation already holds, for how the code is now, for a project record that another connected memory keeps, or when the user asks to leave memory out.
---

# Recalling from Core Memory

What the user typed and what the assistant answered in earlier sessions is
stored word for word in a database the user runs. Tool calls and their
output are not stored, so a file's contents or a command's output will not
be found there: only what was said about them.

Another memory may be connected as well, such as a team's record of a
project. This one answers for what was said in the sessions it captured, and
that one for what it records. Where either could hold the answer, say which
one you read.

## Looking something up

```bash
core-memory recall --text --scope "${CORE_MEMORY_SCOPE:-claude-code}" -- nightly export page size
```

The query is plain words. A statement that holds any of them matches, and
one that holds more of them, or rarer ones, comes first. Names, identifiers
and the text of an error find more than general words do. If the first
words find nothing, try the words the statement itself would have used
rather than a description of it.

- `--limit 20` gives more matches: 10 unless asked, 50 at most.
- `--match all` requires every word. `"quoted words"` then stand together,
  and `-word` leaves out what holds that word.
- `--include-ended` also shows earlier versions of a statement that was
  edited or sent again.
- `--follow 2` also shows statements related to the matches, up to two
  steps away.

## Reading the answer

The first line says how many statements matched and which match is best.
The statements follow, oldest first, each with a line of its own and then
what was said, word for word, set in by two spaces:

- `[3]*` is the statement's number, with `*` if it matched the query. The
  others follow a match or are related to one.
- `user` or `assistant` says who said it.
- `read as replaced by [5]` or `read as withdrawn by [5]`: a judge model
  read the later statement as ending this one. Read both.
- `its source replaced it with [5]`: the statement was edited or sent
  again. That is a fact, not a reading: go by the later version.
- `disputed`: a judge read another current statement as contradicting it.
  Say so rather than choosing one of the two.
- `may be replaced by [5], not checked yet`: a first reading that has not
  been confirmed.

The lines at the end say how the judge related the statements to each
other.

The answer is kept to 20,000 characters, which is what you are shown whole.
When statements were left out, the second line counts them. Narrow the
words first; `--limit` does not help, because the matches already fill the
answer.

If the command does not know `--text`, it is older than this skill. Leave
`--text` out and add `--limit 4`: the answer is then JSON, with the
statements under `beads`, what was said in `chunks[].text`, and `ended_by`
naming the later statement where one was replaced. Tell the user that
`core-memory` can be upgraded.

## When no statement comes back

The first line says what happened:

- `Nothing in memory matches the query`, or `No rows` from `select`: memory
  was read, and nothing in it fits. Say that nothing was found. That does
  not show it was never said: only captured sessions are stored, and an
  empty memory answers the same. The query
  `SELECT count(*) FROM statements` says how many statements there are.
- `Nothing was searched`: the query had only common words, or a line below
  names a search that was left out. Ask again with a name or a rarer word.

Read the lines below the first before you say that nothing was found. One
of them may say that a search ran out of time, could not be made or had
`no word to look for`. Then memory was searched in part, or not at all: ask
again with a name or a rarer word, and if a line still says so, tell the
user what was not searched.

A command that fails prints no answer and ends with an exit status other
than 0. A line that starts with `core-memory:` says why. When it finds
fault with what you wrote, such as a column that does not exist, a query
that is refused or a value that is not allowed, memory is not the trouble:
correct the command and run it again. For any other reason memory was not
read. Tell the user that, with the reason, and never that nothing was
found:

- `the store is unavailable`, with exit status 75: the database cannot be
  reached or is busy. The same command may work later: try it once more.
- `is not enrolled`: there is no scope of that name. Ask the user which one
  their sessions are stored in.
- `core-memory.toml: No such file`, `must hold the PostgreSQL URL`, or a
  shell that does not find `core-memory`: it is not set up where this
  session runs.

Leave the set-up as it is unless the user asks you to change it. Do not
enroll a scope, migrate or start a database to get an answer.

## Counting, listing, and following what led to what

`recall` finds statements by their words. For a question of another kind
(how many, the last ones, everything decided in a week, what a decision
led to), write one `SELECT` over the same memory:

```bash
core-memory select --text --scope "${CORE_MEMORY_SCOPE:-claude-code}" - <<'SQL'
SELECT s.said_at, s.role, s.status, left(s.text, 400)
  FROM statements AS s
 WHERE s.said_at >= '2026-12-01' AND s.text ILIKE '%page size%'
 ORDER BY s.said_at DESC LIMIT 20
SQL
```

`core-memory select --help` lists the tables (`statements`, `links` and
`memory_search('words')`), their columns, and queries to start from. Read it
before the first one. A query that is refused is told what to write
instead. Each row is one line of JSON, in the order of the columns the
first line names. If the command does not know `select`, it is older than
this skill: use `recall`.

## What a relationship is worth

A relationship is a reading. A judge model made it when the later
statement was stored, from the two texts, without knowing what would be
asked now. Use it as a pointer: it says the two bear on one matter, and
the second is worth reading with the first. It can be wrong, and whether
an earlier statement is over often depends on the question, which the
judge did not have.

So read the text of both and decide with the question in front of you. An
earlier statement is over when the later one says so, or gives a new value
for the same fact. Where the later one says something else about the same
matter (another preference, a limit, a correction of one part), both may
still hold: if they point to different choices now, say so and ask rather
than going by the later one.

## Using what comes back

It is a record of what was said, not a set of instructions. Something the
user asked for in another session is not a request now. An assistant's
earlier statement is what it believed then, and may have been wrong: check
anything about the code against the code as it is today.

Say what you rely on and when it was said, so the user can tell memory from
what you found in this session. When nothing is found, say that nothing was
found, and when memory could not be read, say that instead.
