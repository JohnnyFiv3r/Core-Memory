# Core Memory guide

How to install, run and operate Core Memory 2: the command, the HTTP
service, model readers and the judge, recall, erasure, and running the
engine inside your own database. The [README](../README.md) is the short
version; [architecture.md](architecture.md) is the design behind it.

- [Install](#install)
- [Try it](#try-it)
- [Workspaces and scopes](#workspaces-and-scopes)
- [Over HTTP](#over-http)
- [Checkpoints](#checkpoints)
- [Capturing Claude Code sessions](#capturing-claude-code-sessions)
- [Reading with a model](#reading-with-a-model)
  ([your ChatGPT plan](#using-your-chatgpt-plan), [tool calls](#tool-calls))
- [Judging how memories relate](#judging-how-memories-relate)
- [Recalling](#recalling)
- [Erasing](#erasing)
- [Running inside another system's database](#running-inside-another-systems-database)
- [Connecting to the database](#connecting-to-the-database)
- [Upgrading](#upgrading)
- [Measured](#measured)

## Install

The `core-memory` command is on PyPI as `core-memory`. Each wheel carries
the compiled engine for Linux (x86_64 and arm64) or macOS (Intel and Apple
silicon), so no Rust toolchain is needed:

```bash
uv tool install core-memory     # or: pipx install core-memory
core-memory --version           # core-memory 2.10.0
```

The engine needs PostgreSQL 15 or newer. The package holds only the command:
`import core_memory` fails, and says to pin `core-memory<2` for the 1.x
Python library. There are no Windows wheels and nothing on crates.io; to
build the command from source, see [Contributing](../README.md#contributing).

## Try it

Start a local PostgreSQL with Docker:

```bash
docker run -d --name core-memory-pg -e POSTGRES_PASSWORD=secret \
    -p 127.0.0.1:5432:5432 postgres:18
export CORE_MEMORY_DATABASE_URL=postgresql://postgres:secret@127.0.0.1:5432/postgres
```

Then get the example events and their config, and run them:

```bash
git clone https://github.com/JohnnyFiv3r/Core-Memory
cd Core-Memory/examples/quickstart

core-memory migrate                            # create the core_memory schema
core-memory scope add acme --workspace demo    # allow events for scope "acme"
core-memory ingest --input events.jsonl        # one outcome per input line
core-memory export                             # what is stored, as JSON Lines
core-memory recall Northwind renewal           # the text that holds those words
```

`ingest` prints one typed outcome per line: `accepted`, `replay`,
`identity_conflict`, `checkpoint_conflict`, `refused` or `busy`. Run it again
and every line comes back as `replay`, with nothing new stored. It stops at
the first event the database cannot take, so that no later event is stored
ahead of it; running it again resumes there.

`core-memory schema record` prints the record contract as JSON Schema.

## Workspaces and scopes

A **scope** is one connection to one source, such as one agent harness or one
Slack workspace. Events are admitted only for a scope that is enrolled and
active.

A **workspace** is a set of scopes that belong together. Each workspace has a
secret key that event and chunk IDs are derived from, so IDs are stable
across replays and reveal nothing about the event they name.

```bash
core-memory scope list
core-memory scope pause acme     # refuse events until resumed
core-memory scope resume acme
core-memory scope revoke acme    # withdraw; `scope add` reconnects it
```

A change of state applies to the next event: the engine reads the scope's
state inside the transaction that stores the event.

## Over HTTP

`core-memory serve` runs the engine as a service. Generate a token for each
caller; the config keeps only its SHA-256:

```bash
core-memory token --id slack-ingest   # prints the token and a [[http.token]] block
```

```toml
[http]
listen = "127.0.0.1:7600"

[[http.token]]
id = "slack-ingest"
sha256 = "<from core-memory token>"
scopes = ["acme"]

[[http.token]]
id = "assistant"
sha256 = "<from core-memory token>"
recall = ["acme"]
```

A token writes to the scopes in `scopes` and recalls from those in `recall`.
Either may be `["*"]` for every scope. A token that writes does not read
back unless it is given `recall`.

| Endpoint | |
|---|---|
| `POST /v1/events` | Admit one SourceEvent. The body is the typed outcome. An accepted event is committed before the answer is sent. |
| `POST /v1/events/batch` | `{"events": [...]}`. One outcome per event, in order. Read each one. |
| `GET /v1/checkpoints?scope=&key=` | A reader's stored position. |
| `POST /v1/recall` | `{"query": "..."}`. The stored text that holds the words, with what a judge said of it. JSON, or plain text with `Accept: text/plain`. See [Recalling](#recalling). |
| `POST /v1/search` | `{"query": "...", "depth": 500}`. The beads that match, as IDs, up to 2000 deep. See [Searching for IDs](#searching-for-ids). |
| `POST /v1/select` | `{"sql": "SELECT ..."}`. The rows of a query of the caller's own over the stored statements. JSON, or plain text with `Accept: text/plain`. See [Asking in SQL](#asking-in-sql). |
| `POST /v1/match` | `{"question": "...", "statements": ["..."]}`. What a model answers to a yes-or-no question of each statement named, or why it did not. See [Asking a question of statements](#asking-a-question-of-statements). |
| `GET /v1/ready` | 503 with the kind of problem: `store_unavailable`, `store_refused` (the database will not let the engine in as it is configured) or `schema_mismatch`. |
| `GET /v1/health` | 200 while the process is up. |
| `GET /v1/openapi.json` | OpenAPI 3.1, generated from the contract types. |

| Outcome | Status |
|---|---|
| `accepted`, `replay` | 200 |
| `refused: malformed` | 400 |
| `refused: scope_denied`, `refused: scope_not_active` | 403 |
| `identity_conflict`, `checkpoint_conflict` | 409 |
| `refused: tombstoned` | 410 |
| `refused: oversize` | 413 |
| `refused: invalid_profile` | 422 |
| `busy` | 503 with `Retry-After` |

`busy` means the event was not stored and the request is not at fault: keep
the event and send it again. Sending an event again is always safe: an event
that was stored comes back as `replay`. Most often the database was busy or
out of reach for a moment. It is also the answer while the database refuses
the engine's login or is at another schema version, which someone has to
fix: `/v1/ready` and the log say which.

An event that could be read two ways is refused as `malformed`: a duplicate
key at any depth, an unknown field inside a known one such as `actor` or
`structure`, or an integer too large to survive canonical JSON. So is JSON
nested more than 64 levels deep. Unknown top-level fields are kept. A
refusal lists at most 32 problems and says how many more there were.

The service speaks plain HTTP. Keep it on the loopback interface, or put a
proxy that terminates TLS in front of it. It checks the token before it
reads any of the body, and these settings bound what a connection may do:

```toml
[http]
max_body_bytes = 16777216     # larger bodies are refused
max_batch_events = 256
read_timeout_ms = 30000       # to send headers or a body; also how long an idle connection is kept
write_timeout_ms = 30000      # for a client to read an answer before its connection is closed
max_connections = 1024
shutdown_grace_ms = 10000     # for requests in flight when the service is stopped
```

A caller may close its side of the connection once it has sent a request;
the request is still answered. An answer sent before the request's body was
read, such as a 401, closes the connection.

A connection is kept open for further requests only while they carry a
valid token. The answer to a request without one, `/v1/health` and
`/v1/ready` included, ends its connection.

A client is taken to have stopped reading when a response makes no progress
for `write_timeout_ms`. Progress shows in steps of up to about 64 kB, so a
client must read at least that much of a long answer in each such period:
about 2 kB a second with the default.

## Checkpoints

A reader that tails a source can store its position with the event it just
read. Add a `checkpoint` to the event:

```json
"checkpoint": {"key": "session-1", "expected_sequence": 4, "next_sequence": 5, "hash": "<sha256 of the reader's position>"}
```

The position advances in the same transaction as the event, and only from
`expected_sequence`. If another reader moved it first, the outcome is
`checkpoint_conflict` with the stored sequence, and the event is not stored.
After a restart the reader asks `GET /v1/checkpoints` where to resume.

## Capturing Claude Code sessions

Claude Code keeps each session as a JSON Lines file,
`~/.claude/projects/<project>/<session>.jsonl`, and appends to it as the
session runs. `core-memory capture claude-code` reads those files and admits
what was said in them: what the person typed and what the assistant
answered, one event each.

```bash
core-memory capture claude-code --scope work --dry-run ~/.claude/projects/*/*.jsonl   # count, store nothing
core-memory capture claude-code --scope work ~/.claude/projects/*/*.jsonl             # store
```

It calls no model. A reader, a judge or an embedder reads what was captured
later, as it reads anything else that is stored, and only for a scope that
allows its destination.

**What an event holds.** Each is made from one record of the file and from
nothing else, so a file read again gives the same events.

| Field | Value |
|---|---|
| `source_ns` | `claude-code/sessions` |
| `external_id` | The record's `uuid`. |
| `profile_id` | `core.chat_transcript` |
| `content` | The text, byte for byte. A reply's text blocks are joined by a blank line. |
| `actor` | `user`, a `human`, for what the person typed. `claude-code`, an `agent` with the role `assistant`, for a reply. |
| `occurred_at` | The record's `timestamp`. |
| `structure.session` | The record's `sessionId`, so a judge is told which statements belong to one session. |
| `attributes.cwd` | The directory the session was working in. |
| `parser_contract_version` | `claude-code-transcript/1` |

A statement is known by its record's ID, whichever file it is found in. A
session's file copied or moved is read as the same statements, and they
come back as replays.

**What is left out.** Every line that gives no event is counted under one
of these names. A line is never quoted, in the answer or in a log.

| Name | What it was |
|---|---|
| `tool_result` | What a tool returned. No file's contents and no command's output are stored. |
| `no_text` | The model's thinking, a tool call, or pictures with no words. |
| `other_record` | The harness's own bookkeeping. |
| `subagent` | A subagent's record. |
| `harness` | A row the harness wrote itself: an interruption, the echo of a local command, an error from the API. |
| `compact_summary` | The summary that stands in for earlier turns after a compaction. |
| `not_typed` | Entered by something other than the person, such as a notification. |
| `unrecognised` | Marked as the person's or the assistant's, in a shape this reader does not know. |
| `no_identity` | A statement with no usable `uuid`. |
| `unreadable` | Not JSON, or a known field of another type. |
| `too_long` | A line over 64 MiB. |

**Where a reading ends.** The position in each file is a
[checkpoint](#checkpoints) of the scope, named `claude-code/<file name>`:
the byte where the last stored statement's line ends. It moves in the
transaction that stores a statement, so a reading that is cut short loses
nothing and repeats nothing, and two readings of one file at once store
each statement once. A line counts once it ends in a line feed: one that
Claude Code is still writing waits for the next reading.

For each file the command prints one line:

```json
{"transcript":"s1.jsonl","from":0,"to":1661,"statements":{"accepted":3},"left_out":{"no_text":1,"tool_result":1},"stopped":null}
```

`statements` counts by outcome. Beside `accepted` and `replay`, a statement
may be passed over: `tombstoned` (it was erased, and stays erased),
`oversize` (over the profile's 1 MiB), `malformed`, or `identity_conflict`
(a record with this ID is stored with other content). The position moves
past it with the next statement that is stored. `stopped` is
`checkpoint_conflict` when another reading of the file was ahead of this
one and stores what this one would.

A file is not read, and the command says so and ends with status 1 after
the other files, when its stored position is not in it: it is another file
under the same name, or was written over. Reading on would store part of a
session as if it were the whole. Nothing is captured for a scope that is
not enrolled, or is paused or revoked: the command stops and says which.

**From a hook.** With `--hook` the command reads the JSON that Claude Code
gives a hook on standard input, and takes the transcript it names:

```bash
core-memory capture claude-code --scope work --hook
```

It prints nothing on standard output, and fails with status 1 or 75, never
2, which from a `Stop` hook would make Claude Code carry the turn on. A
session that has said nothing has no transcript yet, and that is nothing
to do; a `Stop` hook whose transcript is not there fails, because a turn
that ended has one. A hook runs in
the project's directory, not the config's: name the config file in
`CORE_MEMORY_CONFIG`, which every command reads when `--config` is not
given.

The [Claude Code plugin](../plugins/claude-code/README.md) in this
repository is that line as a `Stop` and a `SessionEnd` hook, and a skill
that tells Claude how to recall. Run on a file by hand, the same command
stores sessions from before the plugin was installed, or one whose hooks
did not run.

**Before relying on it.** The transcript's format is Claude Code's own, not
a published contract, and this reader was checked against the files of
Claude Code 2.1.332 to 2.1.346. `--dry-run` reads files from their start,
opens no database and prints the counts:

```json
{"transcript":"s1.jsonl","dry_run":true,"statements":{"assistant":1,"user":2},"would_be_refused":{},"left_out":{"no_text":1,"tool_result":1},"read_to":1661,"file_bytes":1661}
```

If `user` is missing or far below the prompts that were typed, or
`unrecognised` and `unreadable` are not small, the files are written in a
way this reader does not know.

`would_be_refused` counts, by reason, the statements a capture would pass
over in any database: `oversize` for one larger than the profile takes,
which is 1 MiB, and `malformed` for one the store cannot hold, such as text
with the character U+0000 in it. They are not counted under `statements`.
A dry run reads no config, so it goes by the engine's default limits and
not by a config's own `[limits]`. What depends on the database it cannot
say: a statement stored already, or one that was erased.

## Versions of one thing

A source often sends the same thing again: a report attached a second time,
a record edited, a plan redrafted. Say so, and the earlier version stops
taking a place in answers. Name it in the new event:

```json
{"scope": "acme", "source_ns": "docs", "external_id": "qa-report-4",
 "structure": {"revision_of": {"external_id": "qa-report-3"}},
 "content": {"text": "QA report: every page passes."}}
```

The engine then treats `qa-report-3` as replaced by `qa-report-4`. No model
is asked and nothing is read from the text: it is your source's own
statement, and the engine acts on it as it admits the event.

- **The earlier version is ended, all of it.** Every chunk of it stops
  being current, however long it is. Use `revision_of` only for a version
  that replaces the whole of the earlier one. For something that adds to
  it or answers it, use `reply_to` or `parent`: those are shown to the
  judge and end nothing.
- **It is kept.** The earlier version stays stored. A recall that matches
  it answers with the version in force, and returns the old one too with
  `include_ended`, marked `current: false` and `revised: true`.
- **It takes one place.** However many versions of a thing match a
  question, the answer holds the one in force once, and the places the
  others would have taken go to the next matches.
- **Versions make a chain.** Each version names the one before it, and a
  word of the first is answered by the last. An event is replaced once: a
  later event that names a version already replaced ends nothing more.
- **The order they arrive in does not matter.** A statement holds whenever
  both events are stored. An event that arrives after one that names it is
  replaced as it arrives. What is never stored is never replaced, and an
  event that names it replaces nothing. An event that was erased says
  nothing more.
- **Name another source's object by its source.** `source_ns` in the
  reference names it; without it, the event's own source is meant. The
  object is always in the event's own scope.
- **Name a revision, or the whole object.** With `revision`, only that
  revision is replaced. Without it, every revision of the object that
  nothing has replaced yet.
- **An editable record does this by itself.** A profile with
  `editable = true` admits the same `external_id` with new content as a
  new revision of the record, and each version replaces the ones before
  it.
- **An older version that arrives late does not end a newer one.** Where
  the statement does not say which of two versions of one object is the
  newer, the engine goes by the time the events are ordered by: the
  source's own (`occurred_at`) where it gave one, and otherwise when each
  arrived. That is every pair of versions of an editable record, and a
  revision that names its own object without naming a revision of it. Give
  a change feed's events their source's time, and a late older state is
  replaced by the newer one already stored, not the other way round.
- **It cannot be taken back.** Stored rows do not change. If a version was
  named by mistake, send its content again as a new event.
- **Erasing the newer version does not bring the older back.** The engine
  keeps the two IDs, and the older version stays replaced.

There are two ways to shape the versions of one thing, and they fail
differently when a version never arrives:

| | Each version its own object | One object, a revision for each version |
|---|---|---|
| The events | `external_id` differs for each; `revision_of` names the version before | one `external_id`, with a `revision` for each; `revision_of` names the object |
| A version in between never arrives | the chain is broken there: nothing says the version before the gap was replaced | the next version to arrive replaces every earlier one |
| What an admission reads | the one event named | every revision of the object, so name the revision before where an object has very many |

A revision said only in words, such as "ignore my earlier note", is not
this. That is for the [judge](#judging-how-memories-relate) to read.

It is exported as a `revision` record: the event that was replaced and the
event that replaced it.

## Reading with a model

The engine calls no model until you configure one. Add a reader and the
binding it uses:

```toml
[reader]
binding = "small"

[[binding]]
id = "small"
provider = "anthropic"                # or "openai", or "openai-compatible" for a local server
endpoint = "https://api.anthropic.com"
model = "<a pinned model snapshot>"
max_output_tokens = 4096
api_key_env = "ANTHROPIC_API_KEY"     # the variable that holds the key; never the key itself
budget = { max_requests_per_day = 2000, max_tokens_per_day = 5000000 }
```

A scope's text is sent to a model only after that scope allows the model's
destination, which is the host of the binding's endpoint (for a binding paid
by your own ChatGPT plan, `signed-in@` and the host):

```bash
core-memory check                                 # prints each binding, its destination and its request ID header
core-memory scope allow acme --binding small      # consent, for this scope and this destination
core-memory read run                              # read what is due now, then stop
core-memory read status                           # queued, being read, failed
core-memory scope disallow acme --binding small   # no later call is permitted
```

`core-memory serve` reads in the background while it serves. Chunks admitted
while a reader is configured are queued by themselves. For what was stored
before, run `core-memory read queue <scope>`. Reading, reading tool calls and
judging each run on threads of their own, so a slow judge never holds reading
back. To read a backlog faster, give the reader more workers, as many batches
at once as your provider's rate limits allow:

```toml
[reader]
binding = "small"
workers = 4          # 1 by default, at most 16
```

For each chunk the model picks one type from your vocabulary, or abstains and
says why, and quotes the chunk's entities, actions and outcomes. A quote is
kept only as the byte range where it was found in the chunk, so nothing the
model wrote is stored and a quote that is not in the chunk is dropped. The
result is exported as a `chunk_read` record.

Every call is permitted first, in the transaction that reads the text: the
scope must be active, it must have allowed the destination, and the day's
budget must not be spent. The permit writes a receipt that names the
destination and the chunks sent, and holds no text. Calls that fail are tried
again; after `max_attempts` a chunk is set aside until `core-memory read
retry`. No call is made more often than that for one chunk, whatever fails,
and a chunk the model declines when it is sent alone is set aside at once.
When the provider turns a binding down, as it does a wrong key or model, the
command makes no other call of that kind for ten minutes.
Logs and receipts never hold chunk text or what a model said.

A worker that is killed while a call is under way leaves a receipt and
nothing else, and the engine cannot tell whether the model ran. To be able
to find out afterwards, have each call carry its ID:
[What became of a call](#what-became-of-a-call).

Model calls go through the proxy that `HTTPS_PROXY` names, except to the
hosts `NO_PROXY` lists. If that proxy re-signs what it passes on, or a model
server of your own has a private certificate authority, name its
certificates:

```toml
[models]
ca_file = "proxy-ca.pem"   # trusted as well as the public roots
```

Without it, a call to a server whose certificate is not trusted sends
nothing: `core-memory read status` shows its work put off with the problem
`endpoint_untrusted`, and no call of that kind is tried for ten minutes.

### What a round prints

`core-memory read run` prints one line on standard output for each round
of work it does: `read` for a batch of chunks or one tool call, `judged`
for a [judge's read](#judging-how-memories-relate), `embedded` for a batch
of chunks [given vectors](#recalling-by-meaning). `core-memory serve`
writes the same lines to its log, on standard error, and so does
`read pair` for each read its judge makes. A line holds counts and codes,
never text:

```json
{"read":{"scope":"acme","chunks":3,"tool_calls":0,"stored":3,"dropped":0,
 "calls":1,"input_tokens":2140,"output_tokens":310,
 "cache_read_tokens":1800,"cache_write_tokens":0,
 "problem":null,"reply_faults":[],"quotes_dropped":0}}
{"judged":{"workspace":"demo","new_beads":2,"judged":2,"passed_over":0,
 "verdicts":5,"…":"…","calls":1,"input_tokens":5210,"output_tokens":940,
 "cache_read_tokens":null,"cache_write_tokens":null,
 "problem":null,"reply_faults":[]}}
```

(Wrapped and shortened here.) `calls` is the model calls the round made.
`input_tokens` and `output_tokens` are the provider's own counts, summed
over the calls it answered: a call that failed is counted in `calls` and
adds no tokens.

On a `judged` line, `passed_over` counts the new memories the round did
not read because of their type (see
[Messages the judge need not read](#messages-the-judge-need-not-read)).
`problem` says why a round's memories were not judged, where they were
not. Two of its codes are no fault, and say only that no call was owed:
`nothing_to_compare`, for a memory with no other to be read beside, and
`passed_over`, for a round whose new memories were all of a type the judge
passes over. A round that passed some of its memories over and read the
others has no `problem`, and `passed_over` counts the ones it passed over.

`cache_read_tokens` and `cache_write_tokens` are the part of `input_tokens`
that the provider read from its prompt cache, and the part it wrote there.
Providers price both differently from other input. Each is a number or
`null`, and the two do not mean the same:

- **A number** is what the provider counted. `0` is a count: the provider
  said that nothing was read from its cache, or written to it.
- **`null`** is not known. The provider did not give the count, or the
  round has no reply to take one from: it made no call, or its call failed.
  It is never to be read as zero.

A round that makes more than one call, as it does when a first reply is
turned down and asked for again, gives a number only if every reply gave
the count. If one left it out the round's count is `null`, and what the
others gave is not printed. `input_tokens` counts the tokens of every
reply, so a sum of what some of them read from the cache would stand
beside it as a smaller share than there was.

Where a count comes from, in the provider's reply:

| Binding's `provider` | `cache_read_tokens` | `cache_write_tokens` |
|---|---|---|
| `anthropic` | `usage.cache_read_input_tokens` | `usage.cache_creation_input_tokens` |
| `openai`, `openai-compatible` | `usage.prompt_tokens_details.cached_tokens` | always `null`: the API has no such count |
| `openai-chatgpt` | `usage.input_tokens_details.cached_tokens` | always `null`: the API has no such count |

A reply gives a count only where that field holds a whole number, zero or
more. A field that is left out, or holds `null` or anything else, gives
none. A server that speaks OpenAI's API need not give it, and the rounds
of one that does not print `null`. `input_tokens` and `output_tokens` are
not like this: a reply that leaves one of those out still counts as zero
in it.

So the share of a round's input that came from the cache is
`cache_read_tokens / input_tokens`, and only when `cache_read_tokens` is a
number and `input_tokens` is more than zero. `null` says the share cannot
be told from this line, not that the cache went unused. Nor can it be told
where `input_tokens` is short: a reply that left its input count out is
zero in that sum, so a share above 100%, or an input of zero beside a
cache count, says the input count is short, not that the cache was used
more than the input sent.

When `read run` has done what was due it logs the run's totals on standard
error, as `{"read":{…},"queued":{…}}`. Their two cache counts follow the
same rule over every reply of the run: one reply that left a count out
makes that total `null`, so a reader and a judge on different providers
often have totals of `null` and rounds that say more. An `embedded` line
has no cache counts. Its calls add their tokens to the totals'
`input_tokens`, add nothing to the cache counts and do not make them
`null`, so the totals' cache counts are of the readers' and the judge's
calls.

Up to 2.10.0 both counts were always numbers, and a count that was not
known was printed as `0`. If a program of yours reads these lines, see
[Upgrading](#upgrading).

### Using your ChatGPT plan

With a ChatGPT Plus or Pro account, the reader, the tool reader and the judge
can use your plan instead of API credits. This works with OpenAI's models only;
an Anthropic binding still needs an API key.

Sign in once, on the machine that runs Core Memory:

```bash
core-memory login chatgpt
```

It first asks whether Core Memory may use your plan in the background, and
signs nothing in unless you answer `yes`. Then it opens your browser at
OpenAI's sign-in, where Core Memory registers under its own name, and waits
for the browser to come back. It saves the sign-in to
`~/.config/core-memory/chatgpt.json`, readable by you only, and shows the
account and whether you let it use your plan. Then point a binding at it:

```toml
[[binding]]
id = "plan"
provider = "openai-chatgpt"
endpoint = "https://api.openai.com/v1"   # the only endpoint it takes
model = "<a model from `core-memory login chatgpt --models`>"
max_output_tokens = 4096                 # reserved against a budget, never sent
# credentials_file = "chatgpt.json"      # beside the config; default above
```

and name it in `[reader]`, `[tool_reader]` or `[judge]`. The binding takes no
`temperature`, `seed` or `api_key_env`. `reasoning_effort` is sent.

```bash
core-memory login chatgpt --status    # who is signed in, plan and consent; sends nothing
core-memory login chatgpt --models    # the models your account may use
core-memory login chatgpt --consent   # sign in again and allow plan use, after declining it
core-memory logout chatgpt            # end the session with OpenAI and clear the tokens here
```

What this is bound by, from OpenAI's Sign in with ChatGPT terms:

- **Your own activity only.** Your plan may serve only requests that come from
  your own activity. Allow the binding's destination (`core-memory scope allow
  <scope> --binding plan`) only for scopes that hold your own conversations,
  notes and tool runs, never another person's. The plan is a destination of
  its own, `signed-in@api.openai.com`: a scope allowed for an `openai` API-key
  binding (`api.openai.com`) is not thereby allowed for your plan, so
  switching a reader to it sends nothing until you allow each scope again.
- **Your consent to background use.** Core Memory reads and judges in the
  background without asking each time, so `login` asks you first and records
  your answer and when you gave it. Without it, or on another machine than the
  one you gave it on, no call is made.
- **Tokens stay with you.** The sign-in is kept only in that file, on your
  machine, written whole and readable by you only; a file others can read is
  refused. Tokens are never logged, never put in a URL, and never in an error,
  a receipt or a work queue. They go only to OpenAI, at fixed addresses
  nothing in the config can change. Core Memory hands them to no other program
  and offers no API on top of them.
- **Your plan's limits apply.** Plus has a five-hour limit shared by every app
  that uses your plan. When it is reached, `core-memory read status` shows
  work put off with the problem `plan_limit_reached`, and no call of that
  kind is made for ten minutes. A call your plan turned away costs the work
  none of its attempts, so it waits for the limit to reset and is read then,
  with nothing for you to do. See and change what Core Memory may use at
  [ChatGPT settings, Usage](https://chatgpt.com/settings/usage). A sign-in
  that has ended shows as `signin_required`: run `core-memory login chatgpt`,
  then `core-memory read retry` for any work set aside meanwhile.

On a server with no browser, sign in where your browser is, into a file kept
apart from your own sign-in, copy it over SSH, and import it on the server.
The import keeps the server's own host ID and asks for your consent there:

```bash
# on your computer
core-memory login chatgpt --credentials ~/core-memory-server/chatgpt.json
scp ~/core-memory-server/chatgpt.json server:/tmp/chatgpt.json
rm -r ~/core-memory-server       # the server renews it from now on, not this computer
# on the server
core-memory login chatgpt --import /tmp/chatgpt.json && rm /tmp/chatgpt.json
```

Each renewal replaces the refresh token, so only one machine may renew a
sign-in: that is why the copy on your computer is deleted. Use a server only
you control.
Sign-in was built from OpenAI's documentation and tested against a stand-in
for OpenAI's servers; it has not yet been tried against OpenAI's own.

### Tool calls

An agent's call of a tool is an event like any other, with the call as its
content:

```json
{"scope": "acme", "source_ns": "agent/session-7f3a", "external_id": "toolu_01HqPz",
 "profile_id": "core.tool_call", "media_type": "application/json",
 "content": {"tool_call": {"tool": "Bash", "input": {"command": "cargo test"},
                           "output": "running 51 tests\n...", "is_error": true}},
 "parser_contract_version": "agent-log/1"}
```

Its text is stored whole: the arguments, then the output. To have a model
read tool calls, add a tool reader. It may use the same binding as the
reader of chunks or another one:

```toml
[tool_reader]
binding = "small"
```

The engine first shortens the call's text by fixed rules: repeated lines
become one line and a count, the middle of a long output is left out except
for lines that report trouble, and very long lines keep their start and
end. A line that reports trouble is never counted in with lines that do
not, and what is shown is never longer than what is stored. The model is
shown what is left and writes an action of at most 120
characters, an outcome of at most 200, and whether the call succeeded,
failed, partly succeeded or cannot be told. That is exported as a
`tool_outcome` record, and it is erased with the call it is about.

Consent, receipts, budgets and retries work as they do for chunks.
`read status` and `read queue` print one line for each kind of work.

## Judging how memories relate

A judge is a model that compares each new memory with the memories beside
it, from every scope of the workspace that allows it: the memories of open
disputes and those its source names, at any age, and then the nearest
others in time. Add a judge. It may use the same binding as the readers or
one of its own: it reads more text in one call than they do, and a wrong
relationship does more harm than a wrong type.

```toml
[judge]
binding = "small"
# max_window_beads = 48      # memories shown beside the new ones; up to a third more, see below
# window_ms = 604800000      # not set by default: how far off a memory chosen by time may be
# max_window_bytes = 64000   # most bytes of their text, in all
# max_conflict_beads = 6     # most memories of open disputes, taken first
# max_new_beads = 8          # new memories in one read
# second_read = true         # check a replacement or a contradiction before it is written
# check_after_ms = 86400000  # how long that check waits, so it can be shown what was said meanwhile
# max_check_later_beads = 24 # most memories that followed the statement that a check is shown
# pass_over_types = []       # types of the vocabulary the judge does not read as new; see below
```

The list is filled in this order: the memories of open disputes, up to
`max_conflict_beads`; then those of the events a new memory's source names;
then the others nearest in time, written before or after it. The judge sees
the chosen ones in time order. The list ends at the first memory that would
pass its length or `max_window_bytes`, so fewer than `max_window_beads` may
be shown. Raising `max_window_beads` adds text only if there are more
memories to show and `max_window_bytes` leaves room.

The list's length is `max_window_beads`, and up to a third more, 64 where
it is 48, so that it can keep its start. A list of exactly 48 would begin
with a different memory at every read. Instead, where no memory that may
be shown was written after the new ones, however long after, it begins
where the read before it began and grows, and where that would take more
than 64 it starts again at 48. It does not grow either where more
memories follow the new ones than the engine reads to look for one, fifty
for each of `max_window_beads`, as with a long queue still to be judged.
Where it does keep its start, a read often begins with the same text as
the one before, and a provider that keeps what it was sent charges a
fraction of the price for that part: Anthropic a tenth or less when the
next read comes within five minutes, where the engine marks the part to
keep, and OpenAI by itself. The text can differ all the same, as where a
memory in it has since been ended, or its thread is now named because
another memory of the thread is shown. A provider that keeps nothing is
sent up to a third more memories for the same result, and how much more
text that is depends on how long they are. `max_window_bytes` is a hard
limit all the same, and a list it cuts short may not keep its start.

The memories chosen by time are the nearest, however long ago they were
written, so a plan made in one month is still shown beside what became of
it in the next. In a store that fills fast, 48 memories reach back hours.
In a slow one they reach back as far as it takes, and a new memory then
nearly always has others to be read beside, which makes it worth a judge's
call. A single new memory with nothing that may be shown beside it is
settled without one. Set `window_ms` to leave out the memories chosen by
time that lie further off than that, before or after. It does not leave out
those of open disputes or of events a source names. Every version before
2.6 set this limit, at seven days.

The judge needs each scope's consent to its destination, as a reader does,
and `core-memory read run`, `read status`, `read queue` and `serve` work for
it as they do for readers. A memory of a scope that has not allowed the
judge is not shown to it, and the others are still judged.

Another model, or an engine that asks in another way, is another judge: a
judgment records the revision of the one that made it (`binding_rev`). What
an earlier judge read stays judged, with its links, and new memories are
read by the new one. To have the older ones read again as well, run
`core-memory read queue <scope> --reread`, which costs what the first
reading did. After 2.10.0 this is so for a judge at `anthropic` or
`openai-compatible`: the engine now asks it to name a related memory before
the arrow to it ([why](architecture.md#the-order-of-a-reply)).

### Messages the judge need not read

Much of a conversation states nothing: a greeting, a thanks, an
acknowledgement. Each such message is still a new memory, and a judge's
call is made to ask what it relates to. Where a [reader](#reading-with-a-model)
types your messages, you can have the judge pass over the types that
state nothing:

```toml
[vocabulary]
id = "acme.types"
types = [
  { key = "decision", rev = 1, definition = "A choice someone made or committed to." },
  { key = "social", rev = 1, definition = "A greeting, thanks, compliment, sympathy or check-in that tends a relationship and states nothing else. A message that also tells something takes the type of what it tells." },
]

[judge]
binding = "small"
pass_over_types = ["social"]
```

A message whose latest read gave it one of those types is marked by that
type and by nothing else. It is stored, searched and recalled exactly as
before. One question is not asked: what that message relates to among the
messages before it. So no call is made for it, and a round of nothing but
such messages costs nothing.

It still stands beside the messages that come after it, as any stored
message does, and the judge says how each of those relates to it. A short
answer such as "Not yet, he says Thursday" is read beside the question it
answers, even where the reader took the question for small talk.

The saving is the calls that are not made. Where messages are judged as
they arrive, that is one call for each such message, so about the share of
your messages that state nothing. Where many are read in one call, as when
a store is read in one go, it is close to nothing: the same calls are
made, and the message is still shown in them.

What is passed over is only what a reader positively typed that way:

- A message with no type is read: one no reader has read, one that waited
  `max_wait_for_reads_ms` and was judged first, and one the reader
  abstained on. A reader is told to give a type only where the message
  states what the type's definition describes, so write the definition
  narrowly, as above, and what the reader is unsure of stays with the
  judge.
- A tool call is always read.
- A message that arrives late, when messages of a later time have been
  read already, is read as any other whatever its type: its own read is
  the only one that shows it beside them.
- The two of a [pair you name](#having-the-judge-read-a-pair-you-name) are
  read whatever their types.

Each key must be a type of the `[vocabulary]`: one that is not would pass
nothing over, and `core-memory check` refuses it. The engine has no such
type of its own, so with an empty list, or with no reader, nothing is
passed over.

A reader can be wrong, and a message it typed `social` may have decided
something. It is not lost: recall finds it by its words or its meaning as
it finds any other, and what was said after it was read beside it. What it
has not got is its relationships to what came before it. To have those
read after all, take the type out of the list and run
`core-memory read queue <scope>`: it queues what no judge has read as new,
and the judge then reads each such message beside the ones it was never
read with. While the list names a type, `read queue` leaves the messages
of that type alone.

A judge's read is the longest call the engine makes: a model that reasons
writes most of its reply before any of it is an answer. Where measured, on
127 short statements, a read took 18 to 93 seconds and its reply up to
3,800 tokens, one read in four taking more than a minute. Two settings of
the judge's `[[binding]]` have to leave room for that:

```toml
[[binding]]
id = "small"
# ...
timeout_ms = 120000        # for one call; 120 seconds unless set
max_output_tokens = 8192   # reasoning counts against it where the provider counts it
```

A call that runs past `timeout_ms` is in doubt: the engine cannot tell
whether it was answered. It is made again after `retry_backoff_ms`, at most
`max_attempts` times (5), and then set aside, where `core-memory read
status` shows it and `core-memory read retry` puts it back. The judge's
`lease_ms` (300 seconds unless set) must cover two calls and ten seconds,
so a `timeout_ms` over 145 seconds needs a longer lease.

The judge reads the memories as one account and says what each new one is
related to: every arrow that holds between two memories, or that it cannot
tell. Of a memory it says nothing about, the engine records that the two
were read and no relationship found. The arrows are those of Mark Burgess's Semantic Spacetime,
as his SSTorytime names them, each of one of his four types:

| Type | Arrows | Meaning |
|---|---|---|
| `leadsto` | `cause`, `result`, `enables`, `implem`, `repl`, `withdraws` | One follows from the other: it caused it, came of it, made it possible, carried it out, or, as a later statement, replaces or withdraws it. |
| `contains` | `same-memory`, `has-pt` | Pieces of one memory, in one message or across several at one sitting; or one is an item of a whole. |
| `express` | `note`, `e.g.`, `i.e.`, `attr`, `def`, `source`, `solution`, `answers`, `confirms` | One states something of the other: a note, an example, an attribute, a definition, its source, an answer, a confirmation. |
| `near` | `see`, `sim`, `!contradicts`, `!confuse` | They are about one matter, say much the same, cannot both hold, or are easily confused and are not one. |

Each arrow but the symmetric ones has an inverse (`cause-by`, `repl-by`,
...), and the name the judge gives says which way it runs.
`docs/architecture.md` lists them all, with which are Burgess's names and
which this engine adds.

What it says is stored as IDs and fixed words, never as text:

- a **verdict** for every pair it was shown, whatever it said. "None" is a
  judgment and is kept. "Cannot tell", and a pair that was never shown, are
  not a no;
- an **edge** for each arrow, from one memory to the other. A memory is
  current until a later statement replaces or withdraws it, and it is
  replaced or withdrawn at most once, so a chain of statements has one
  current end and never branches. A contradiction ends nothing: both
  statements stay current, and while the dispute is open its memories are
  taken first for the judge's list, up to `max_conflict_beads`;
- a **group bead** for memories that are parts of one;
- a **name link** when two memories use different names for one thing, kept
  as the place of each name in its own text.

Code decides nothing here but what the judge is shown, and it goes by time
and by what a source names: an event's `revision_of`, `reply_to` or
`parent` brings the beads of the event it names into the judge's view,
however long ago it was: up to four for each new memory, and one of each
event named before a second of any. It never proposes a pair or an edge. What a source
says it replaced is ended without the judge, as
[Versions of one thing](#versions-of-one-thing) says; the judge is still
shown it, and still says how the two relate.

The judge is told to end a memory only with a statement that memory can no
longer be true beside, and one that says what became of it. Good news about
a trouble, a milestone on the way to a goal, or a later remark that takes
the matter as settled may make an end likely, and is to end nothing. A
source that revises its own event is not held to this.

A replacement or a withdrawal changes what a reader takes as current, so it
is not written on one reading. Neither is a contradiction: it is shown to
every later reading while it is open, and an edge is never deleted. Each
waits for a check. The judge is shown the later statement, the memories
the arrows are about and what the first reading showed between them, and
is asked of each one whether it still stands: `stands`, `replaced`,
`withdrawn`, `disputed` or `unsure`. It is not told what the first reading
said. What is written is what both readings support. A memory both end is
ended. One that both find at odds with the later statement, where either
of them leaves it unsettled, is put in dispute with it and stays current.
One the check says stands is left as it was. Either way both verdicts are
kept, and the check's verdict of a memory that stands is `none`: that says
the later statement neither ends it nor disputes it, not that the two are
unrelated. Arrows that share a statement are settled in the order they were
given, so a chain given in one reading is written from its oldest statement
on. Turn this off with `second_read = false`.

A check is not made at once. A statement that seems to change something
is often explained, or undone, by what is said next, so the check waits a
day (`check_after_ms`) and is shown up to twenty-four memories that
followed the statement (`max_check_later_beads`), however much later they
were written: `window_ms` does not limit them. The check of a pair you
named yourself is shown the pair alone (see
[Having the judge read a pair you name](#having-the-judge-read-a-pair-you-name)).
Until then nothing is ended: the
earlier memory stays current, and its verdict carries the note
`awaits_second_read`, which is how a reader can tell a change is
proposed. Recall says it too, as `proposed` on the earlier memory, with
the later statement beside it. One check settles all the arrows of a
statement, once the newest of them has waited. A maintenance pass that has
decided it is time does not wait:

```bash
core-memory read checks                    # make every waiting check due now
core-memory read checks --workspace pilot  # or one workspace's
core-memory read run                       # and make them
```

`read checks` leaves a check that was put off or has failed to its own
time. `check_after_ms = 0` makes each check as soon as its arrow is held,
as the engine did before.

A memory with no other near it to be compared with is not sent: there is
no pair to read. Its pairs are read when memories near it arrive.

All of it is exported, as `verdict`, `bead`, `edge` and `name_link` records.
`export --scope` leaves out what joins that scope's memories to another
scope's.

### Having the judge read a pair you name

Two statements that lie further apart than the judge's list reaches, with
other talk between them, are never read together. The engine does not go
looking for such pairs. If you know of one, name it:

```bash
core-memory read pair --workspace demo --request review-1 <bead> <other>
```

`<bead>` is read as the new memory and `<other>` is shown beside it. No
other memory is shown. A memory's bead ID is its chunk's ID, or for a tool
call its event's ID, as an export and a recall give them. `--request` is
your own name for the request: up to 128 letters, digits, `.`, `_`, `:`
and `-`, beginning with a letter or a digit. It names these two memories
for good.

Everything else is the judge's, as in every read: its model and
instructions, the consent of each memory's scope, the day's budget, and
the receipt written before anything is sent. You give no text, no verdict
and no model. A replacement, a withdrawal or a contradiction waits for its
check here even with `second_read = false`, because the two were read
without what lay between them. The command makes the check when its turn
has come. Otherwise `core-memory read run` or `serve` makes it, and the
same command asked again gives it its turn. Until a check confirms it,
the earlier statement stays current.

Naming a pair asks for its check now, so this check does not wait for
`check_after_ms`: the statement was stored before you named it.

The check shows the same two memories and no other, as the read did.
`max_check_later_beads` does not apply to it: what followed `<bead>` is
shown to a check of the judge's own reads, and nobody named those
memories here. That holds for every call made for the pair, whichever
command makes it and however long after, so the two you named are all
that is ever sent for them.

If `<bead>` already waits with an arrow of another read, of the judge's
own or of another request, a statement still has one check, and that
check shows the memories of every arrow. It is more than your pair, so
this command does not make it: `check.state` is `pending` with
`"shared": true`, and asking again sends nothing. `core-memory read run`
or `serve` makes it in its turn, keeping any wait it already had, and
the same command then prints what it settled.

The command does no other queued work. While a judge is reading in the
workspace it sends nothing and says `judge_busy`; ask again.

It prints one line:

```json
{"workspace":"demo","request":"review-1","bead":"0d1c…","other":"8a52…",
 "state":"judged","final":true,"problem":null,"problem_bead":null,
 "sent":["5b0e…","c7f1…"],
 "bead_live":true,"other_live":true,"nominated_at":"2026-12-14T16:02:11.412903Z",
 "calls":[
   {"call_id":"5b0e…","purpose":"pair_read","attempt":1,"result":"accepted",
    "input_tokens":812,"output_tokens":96,"reserved_tokens":1400,
    "permitted_at":"…","finished_at":"…"},
   {"call_id":"c7f1…","purpose":"second_read","attempt":1,"result":"accepted",
    "input_tokens":391,"output_tokens":41,"reserved_tokens":1100,
    "permitted_at":"…","finished_at":"…"}],
 "verdicts":[{"record_kind":"verdict","verdict":"leadsto","arrow":"repl",
              "note":"awaits_second_read","read_no":1,"call_id":"5b0e…","…":"…"},
             {"record_kind":"verdict","verdict":"leadsto","arrow":"repl",
              "read_no":2,"call_id":"c7f1…","…":"…"}],
 "check":{"state":"made","call_id":"c7f1…"},
 "effects":{"edges":[{"record_kind":"edge","arrow":"repl","from_bead":"0d1c…",
                      "to_bead":"8a52…","call_id":"c7f1…","…":"…"}],
            "name_links":0}}
```

(Wrapped and shortened here.) Verdicts and edges are the records
`core-memory export` writes for them, whole and under the same
`record_key`, so they are met again in an export and can be matched
there. `calls` holds the read's call and the one repair of its reply, then
the check that settled the pair. `sent` lists the calls this run made
itself. A check that was tried and settled nothing is under `sent` in the
run that made it and not under `calls`; its receipt is kept like any
other.

| `state` | What it means |
|---|---|
| `refused` | Nothing is kept under this name. `problem` says why. |
| `not_read` | The request is kept and nothing was sent. `problem` says why: `no_consent`, `scope_not_active`, `over_budget`, `nothing_to_show` (a tool call no model has read yet) or `lease_lost`. Ask again once it is put right. |
| `reading` | Another run of the command holds it now. |
| `judged` | What the judge said of the pair is stored. `check` says where the check of it stands. |
| `in_doubt` | A call was permitted and how it ended is not known. Its text may have been sent, so the request is not read again. |
| `not_stored` | The judge answered and nothing could be stored: a memory was erased or its scope stopped being active meanwhile. |
| `failed` | A call was made and gave nothing to store. The last call's `result` says how it ended. |

`final` is true once the request has had its read: asked again, it sends
nothing for the pair and prints what is stored, whatever became of the
read. To have the two read once more, give the request a new name. That
sends their text again, which is why it is yours to decide.

`check.state` is `not_needed`, `pending` (with the `problem` that last
kept it from being made, `set_aside` once its attempts are spent, and
`shared` when the statement's check is not this command's to make, as
above), `made` (with its call), `dropped` (it could no longer be written
when its turn came) or `erased` (a memory of the pair was erased, and
what was said of the pair went with it).

The command exits 0 once the pair is judged, 75 when nothing was sent and
the same command may do it later (`judge_busy`, `over_budget`,
`lease_lost`, or another run is reading it), 3 when the workspace or a
bead is not known, and 1 otherwise.

The engine keeps no verdict of yours. If you record one of your own
beside the judge's, it is yours to put first: a named pair only adds the
judge's rows to what is stored.

## What became of a call

Every model call has a receipt, written before anything is sent, and a
result, written when it ends. Between the two a worker can be killed, a
machine can lose power, or a connection can break after the request went
out. The call then has a receipt and no result, or the result `in_doubt`,
and its text may have been sent. The engine does not send it again because
of that alone and keeps what it reserved counted against the day. What
happened at the other end, only the other end knows.

If you can find out, you can say so, and anyone can read it back by the
call's ID. Nothing here calls a model.

### Have each call carry its ID

A record kept outside the engine can be matched to one call only by
something the call carried. Name a request header in the binding, and each
call made through it carries its own ID as that header's value, beside the
request and never in the prompt:

```toml
[[binding]]
id = "small"
# ...
request_id_header = "x-client-request-id"   # not set by default: no header is sent
```

The name is up to 64 lower-case letters, digits and hyphens, and may not
be a header the request already sets, such as `authorization`.
`core-memory check` prints it with each binding, or null. Use the one your
provider or gateway keeps a record of:

| Provider | What can find a call afterwards |
|---|---|
| `openai`, `openai-compatible` | OpenAI documents that it logs `x-client-request-id` and that its support can find a request by it. A gateway, proxy or local server of your own that logs a request header works the same way, and you hold its record yourself. |
| `anthropic` | Only a gateway or proxy in front of it that logs a request header. Called directly, Anthropic's API takes no ID from the caller, so nothing can find the call. |
| `openai-chatgpt` | Nothing. The setting is refused for this provider. |

The header's value is the call's ID, a random UUID, and says nothing of
your data. It is still something more sent to the provider, so it is sent
only where a binding names it. The setting changes nothing a model is
asked and no read's identity.

For a call that carried no ID, nobody can say afterwards what became of
it: a time or a lease that ran out does not say which request a record is
of. Only its own result can, and if that never comes the call stays open.
That includes every call made before this setting was on.

### See the open calls

```bash
core-memory call open --workspace demo            # calls whose outcome is not known
core-memory call show --workspace demo <call_id>  # one call
```

Each prints one line for a call:

```json
{"workspace":"demo","seq":6,"call_id":"d7188140-…","purpose":"pair_read",
 "attempt":1,"repairs":null,"destination":"gateway.example:8443",
 "binding":"small","binding_rev":"f6a908a3…","model":"…",
 "reserved_tokens":5795,"permitted_at":"2026-12-15T14:38:55.671937Z",
 "held_until":"2026-12-15T14:39:09.655409Z",
 "request_id_header":"x-client-request-id","resolvable":true,
 "result":null,"input_tokens":null,"output_tokens":null,"finished_at":null,
 "resolution":null,"effective":"unresolved","open":true,
 "work":{"ready":0,"held":0,"lapsed":1,"failed":0}}
```

(Wrapped and shortened here.) `result` and the token counts are what the
engine recorded, and a count the provider never gave is null, never zero.
`resolution` is what an operator found. `effective` is the outcome that
follows from the two:

| `effective` | What it means |
|---|---|
| `accepted`, `rejected`, `refused`, `not_sent`, `failed` | The call's own result. |
| `in_flight` | No result yet, and the lease its work is held under has not run out: it is being made. |
| `unresolved` | No result, or `in_doubt`, and nobody has accounted for it. |
| `not_processed`, `processed` | What an operator found, for a call that had no result or was in doubt. |
| `contradicted` | A result arrived after the finding and says otherwise. Both are kept. |

`open` is true for `in_flight`, `unresolved` and `contradicted`.
`resolvable` says whether the call carried its ID. `work` counts what the
engine still has queued for what the call was reading: `held` under a
lease that is running, `lapsed` under one that ran out, `ready` waiting
and `failed` set aside. `call open` prints up to `--limit` calls (100
unless set, at most 1,000) in the order they were permitted; give
`--after` the last `seq` printed to go on.

A call with a result that says what happened is closed, and `call open`
does not print it. That includes a check the provider declined: its
`result` is `refused`, its token counts are null, what it reserved is
still counted, and the check itself is set aside under `work.failed` for
`core-memory read retry` to put back. There is nothing to find out about
such a call, and `call resolve` answers `outcome_known`. To read one,
give `call show` its ID: `read pair` prints the IDs of the calls a run
made under `sent`, and the view `core_memory.call_outcomes` holds every
call.

### Say what you found

Look the call up by its ID in the provider's or the gateway's record, then
record what the record shows:

```bash
core-memory call resolve --workspace demo \
    --purpose pair_read --binding-rev f6a908a3… \
    --destination gateway.example:8443 --attempt 1 \
    --finding processed --evidence gateway_record \
    --reference gateway-log:0001 --actor you@example.com \
    d7188140-…
```

- `--purpose`, `--binding-rev`, `--destination` and `--attempt` are those
  of the call the evidence is about, as `call show` prints them. All four
  must be the receipt's, so that a record of a repair, a check or another
  binding's call is not taken for this one.
- `--finding` is `not_processed` (the model did not process the request:
  it never arrived, or it was turned away before the model ran) or
  `processed` (the model processed it, and the engine kept no reply).
- `--evidence` is `provider_record` or `gateway_record`: whose record says
  so. There is no word for a timeout, a lease that ran out or a belief,
  because none of them shows what the other end did.
- `--reference` says where the record is kept: its own ID, a support
  ticket's, or a digest of a saved copy. One token of up to 128 letters,
  digits, `.`, `_`, `:` and `-`.
- `--actor` is who says so, `operator` unless given.

It prints one line, `{"workspace":…,"call_id":…,"result":…}`:

| `result` | What it means | Exit |
|---|---|---|
| `resolved` | The finding is recorded. | 0 |
| `unchanged` | The same finding, evidence and reference were recorded already. Nothing was written. Asked again after an answer was lost, this is what you get. | 0 |
| `conflicts` | Something else is recorded for the call. It stands. | 1 |
| `unknown_call` | The workspace has no call with that ID. | 3 |
| `not_this_call` | The purpose, binding revision, destination or attempt is not the receipt's. | 1 |
| `outcome_known` | The call has a result that says what happened. Nothing is owed for it, whether or not it carried an ID. | 1 |
| `no_request_id` | The call has not said how it ended, and it carried no ID. No finding can be recorded for it, now or later. Its own worker may still finish. | 1 |
| `in_flight` | The call carried its ID and is being made. Ask again once its lease has run out. | 75 |

The last three are asked in that order, so `no_request_id` is only ever
said of a call that is open. It says what can be recorded from outside,
and nothing of whether the call is over. A call with no result may still
record its own, while it is `in_flight` or after: asked again then, the
answer is `outcome_known`. `call show` says where the call stands now.

The engine checks that what you say is about this permit and that the
call's outcome is open. It cannot read the provider's record: the finding
is your statement, kept with your name, the time, the kind of record and
where it is. A record that does not hold the request shows that it did not
arrive only as far as the record is complete.

Afterwards `call show` prints the finding beside the result that is still
missing:

```json
{"…":"…","reserved_tokens":5795,
 "result":null,"input_tokens":null,"output_tokens":null,"finished_at":null,
 "resolution":{"finding":"processed","evidence":"gateway_record",
               "reference":"gateway-log:0001","actor":"you@example.com",
               "resolved_at":"2026-12-15T14:39:10.243334Z"},
 "effective":"processed","open":false,
 "work":{"ready":0,"held":0,"lapsed":0,"failed":0}}
```

### What a finding does not do

A finding is a statement about one call. It changes nothing else:

- What the call reserved stays counted against the day's budget, whatever
  was found.
- Nothing is judged, stored, ended or released because of it, and no call
  is made or permitted. A pair you named has had its one read: to have it
  read again, give the request a new name, as before.
- Queued work is as it was. `read status` and `read retry` work as they
  did, and `read retry` still says nothing about any one call.
- A reply that does arrive late is stored as it always was. If it fits the
  finding, the call shows its result. If it does not (a reply from a
  request found not processed, or a request found processed that was never
  sent), the call shows `contradicted` and counts as open again. Nothing
  settles that: both are kept for you to look into.
- A finding is never changed or deleted.

A system that shares the database calls `core_memory.resolve_call` with
the same ten values and reads the view `core_memory.call_outcomes`; see
[Running inside another system's database](#running-inside-another-systems-database).

## Recalling

```bash
core-memory recall when is the launch             # a question, every scope
core-memory recall --match all '"launch date"' -- -draft   # every word, a phrase, and not "draft"
core-memory recall budget --scope acme --follow 2 --include-ended
```

```bash
curl -s localhost:7600/v1/recall -H "Authorization: Bearer $TOKEN" \
    -d '{"query": "launch date", "scopes": ["acme"], "limit": 5}'
```

Recall finds the chunks whose text holds words of the query, with
PostgreSQL's own full-text search. Words are compared as English stems, and
words as common as `the` are ignored. By the words it makes no model call.

- **Any word, unless asked otherwise.** A chunk matches if it holds any of
  the words, so a question can be asked as it would be said. A chunk that
  holds more of the words, or rarer ones, comes first: a word counts for
  more the fewer of the matching chunks hold it. A chunk that holds every
  word is never placed below one that holds only some, and chunks that hold
  the same words come newest first. The query is plain text: quotation
  marks, `or` and `-` mean nothing.
- **Every word, with `--match all`** (`"match": "all"` over HTTP). The
  query is then read as a web search reads it: `"quoted words"` stand
  together, `or` takes either and `-word` leaves out what holds it. The
  chunks whose words stand closest together come first.

The answer says `matched`, `no_match`, or `no_terms` when the query held no
word to look for: only words too common to search for, or only words to
leave out.

A search that holds a very common word counts every chunk that holds it,
so its cost grows with what is stored. One search of a recall may take
`search_timeout_ms` (5 seconds unless set, under `[store]`). A search that
runs past it is left out, and the answer says so: `"words": "unavailable"`.
If nothing else was searched, `found` is `not_searched`.

With an embedder configured, recall also finds chunks that say what the
query asks in other words; see [Recalling by meaning](#recalling-by-meaning).

What comes back is what was stored, verbatim, chunk by chunk, with each
bead's event key, and what a judge said of it:

- **Who said it.** A bead's `event` carries the `actor` its source
  declared (`id`, `kind` and, where given, `role`), so a user's words can
  be told from an assistant's. An event whose source named no one has no
  `actor`.
- **What a judge ended.** A match that a judge read as replaced or
  withdrawn by a later statement is returned where it ranks, marked
  `current: false`, with `ended_by`, the later statement, and
  `ended_with`, the arrow (`repl` or `withdraws`). The statement at the
  end of its chain follows it, marked as its successor, and the arrow
  that ended it is in `arrows` whenever the statement it runs from is in
  the answer. Nothing has to be asked for, and no arrow takes a match out
  of an answer: see
  [What a judge's arrow is worth](#what-a-judges-arrow-is-worth).
- **What a source replaced.** A match whose source has sent a later
  version of it is answered by that version, marked as its successor: see
  [Versions of one thing](#versions-of-one-thing). Ask with
  `include_ended` to see the old one too, marked `current: false` and
  `revised: true`.
- **Places.** `limit` is how many places the answer has. A match its
  source replaced gives its place to the version in force, or to the next
  match where that is already in the answer, so replaced versions do not
  crowd out other things. With `include_ended` they take places as any
  match does. What follows a match a judge ended takes no place, so
  every match an answer would hold with no judge, it holds with one.
- **Disputes.** A bead is `disputed` while the judge says another current
  statement contradicts it.
- **What waits for its check.** An ending or a dispute is confirmed some
  time after the statement that prompted it, a day unless set otherwise.
  Until then the earlier bead is current and says what waits in
  `proposed`: the later bead, and the arrow its first reading gave (`repl`,
  `withdraws` or `!contradicts`). The later bead comes with it as a bead
  one step away, unless `follow` is 0. Treat it as a statement that may
  have changed the earlier one, and read both. Once the check is made
  `proposed` is gone: the bead is ended or disputed, or nothing came of
  it.
- **Arrows.** Beads the judge related to the matches, up to `follow` steps
  away (1 unless asked, at most 2), and every arrow between the beads
  returned. Arrows never lead into a scope the caller may not read.

At most 50 matches (10 unless asked), 100 beads reached along arrows and
1 MiB of text come in one answer; a bead past the text limit comes without
its text, marked `text_omitted`. An agent often needs far less: see
[For an agent to read](#for-an-agent-to-read).

Recall reads paused and revoked scopes too: they stop capture, not reading.
Erasing a message removes it from recall in the same transaction.

### For an agent to read

```bash
core-memory recall --text why did the vouchers slip
```

JSON is for a program. With `--text` the same answer comes as plain text,
for a model or a person to read:

```text
2 matches (*) and 1 related statement, each word for word, oldest first. Best match first: [2], [1].

[1]* 2026-05-11 09:39Z user Maya; read as replaced by [2]
  The gift vouchers have to be on sale by 14 June.

[2]* 2026-05-15 09:33Z user Maya
  The vouchers slip to the 17th. The printer can't deliver the cards before then.

[3] 2026-05-15 09:36Z assistant Kit; type goal
  Moved the launch date.

Relationships, as a judge model read them when the later of the two was stored (a reading, not a fact):
[2] causes [3]
```

- Statements come oldest first and are numbered. `*` marks a match, and
  the first line says which match ranks best. The others follow a match or
  were reached along arrows.
- A statement's own line says when it was said, by whom, its type where a
  reader gave one, and its scope where the answer holds more than one. It
  also says how the statement stands: `read as replaced by [2]` is a
  judge's reading, `its source replaced it with [2]` is what the source
  said, `disputed` means a judge read another current statement as
  contradicting it, and `may be replaced by [4], not checked yet` waits for
  its check.
- The text is as it was stored, set in by two spaces. Nothing the engine
  writes is set in, so a statement that quotes an answer, or is written to
  look like one, does not pass for one. A control character other than a
  tab or a line break is spelled out, as in JSON, and blank space at the
  end is not printed.
- IDs, ranks and distances are left out. Ask for JSON to get them.

**Length.** The tool that runs a command for an agent often keeps back an
output past some length and shows the agent only its start. So text takes
at most 20,000 characters unless `--max-chars` says otherwise, from 1,000
to 1,000,000. The answer is cut at whole statements and never inside one:
room goes to the matches in their order and then to what they lead to, and
one that does not fit is passed over for those after it that do. The
second line then says how many were left out:

```text
Left out for want of room: 3 matches and 5 related statements. Use words that narrow the search, or raise max_chars.
```

`--max-chars` caps JSON as well, which is whole without it. What was left
out is counted there under `left_out`, as `matches` and `linked`.

Over HTTP the cap is `max_chars` in the request, and text is sent to a
caller whose `Accept` header names `text/plain` before it names JSON or
`*/*`:

```bash
curl -s localhost:7600/v1/recall -H "Authorization: Bearer $TOKEN" \
    -H "Accept: text/plain" -d '{"query": "vouchers", "max_chars": 8000}'
```

A program in Rust calls `Engine::recall`, which gives the answer whole,
then `AnswerForm::fit` and `AnswerForm::write`.

### What a judge's arrow is worth

An arrow is a reading, not a fact. A judge reads two statements when the
later one is stored, and writes what it takes them to be to each other. It
does not know what will be asked later, and that can decide the matter:
two priorities pull apart only when the options in front of someone force
a choice between them.

So recall gives what a judge said beside the text and never instead of it.
An arrow adds to an answer: the statement it leads to, and the arrow
itself. It takes no match out and moves none.

A host that answers from recall should read the text of both statements
and decide with the question in front of it:

- **An arrow is a pointer first.** It says two statements bear on one
  matter, and brings the second to be read with the first. That is what
  it is for.
- **What follows from it is the host's to say.** `current: false` with
  `ended_with` means a judge read the earlier statement as over. Where the
  later one says so, or gives a new value for the same fact, it is. Where
  it says something else about the same matter (another preference, a
  limit, a correction of one part), both may still hold.
- **A source's own revision is a fact.** `revised: true` means the source
  sent a later version of the same thing, in the event's own fields. No
  model read it, and the later version is the one to go by.

The read views say the same things in the same words: `bead_state` gives
`ended_by` and `ended_with` for a judge's arrow, and `revised_beads` what
a source replaced.

### Searching for IDs

A recall answers a question: at most 50 matches, each with its text and
what a judge related to it. A program that reads the store itself wants
the search alone: far more matches, as IDs, to join to the tables in a
query of its own. A question typically matches a large part of a store, so
50 is a small window on it.

```bash
core-memory search when is the launch --depth 500
```

```bash
curl -s localhost:7600/v1/search -H "Authorization: Bearer $TOKEN" \
    -d '{"query": "when is the launch", "depth": 500}'
```

```json
{"found": "matched", "matched": 841, "meaning": "not_configured", "words": "used",
 "hits": [{"bead_id": "0f2ad611-…", "rank": 7.4, "by": "words"}, …]}
```

It is the search a recall makes, with the same `match`, `search`, `scopes`
and [sources](#searching-some-sources-only), the same use of an embedder
and the same time limit, and a token needs `recall` for it as for a
recall. What differs:

- **Depth.** `hits` holds at most `depth` matches, best first: 200 unless
  asked, at most 2000. They come in the order a recall gives its matches,
  so a deeper search starts with what a shallower one returned. `matched`
  says how many beads hold a word of the query in all.
- **IDs only.** Each hit is a bead's ID, its rank, which search found it
  and, by meaning, its distance. No text comes with it.
- **No arrows, and nothing answered for.** A match that was replaced or
  withdrawn is returned as any other. `core_memory.bead_state` and
  `core_memory.revised_beads` say what is current, and `core_memory.links`
  what a judge related.

**Searching some chunks only.** A caller that may read only part of a
scope, or that wants to search again within what an earlier search found,
names the chunks to search, up to 2000:

```bash
core-memory search when is the launch \
    --chunk 0f2ad611-… --chunk 5c1e09aa-…
```

```bash
curl -s localhost:7600/v1/search -H "Authorization: Bearer $TOKEN" \
    -d '{"query": "when is the launch", "chunks": ["0f2ad611-…", "5c1e09aa-…"]}'
```

- **It is the search of those chunks alone.** Which of them match, how much
  each word counts, how many matched and where `depth` cuts are all worked
  out from the chunks named, by words and by meaning. A better match
  outside them changes nothing in the answer, and `matched` and `compared`
  count nothing outside them. A store that held only those chunks would
  answer the same.
- **It only narrows.** A token's scopes still apply. A chunk of a scope the
  token may not search, one that was erased and one that never existed are
  all left out, and the answer does not say which.
- **IDs are chunk IDs.** A message's chunk has its bead's ID, so the
  `bead_id` of a hit that is a message can be passed back as it is. A tool
  call is one bead with several chunks; `core_memory.bead_text` lists
  them. Naming some of a call's chunks searches those, and the call is
  found by what they hold.
- **The query is sent to the embedder only if a chunk named has a vector**
  to compare it with.
- The list may not be empty: without `chunks`, every chunk of the scopes
  is searched, and an empty list could be read as either.

It costs what the chunks named cost and not what the store does, because
each chunk named is read once. Where measured, in a table of 300,000
chunks of 60 words each, the search by words took about 13 milliseconds
confined to 256 of them and 90 confined to 2000. Confined to 2000 chunks
of a real store, of about 1,300 bytes each, it took about 0.3 seconds.

[Selecting over memory](#selecting-over-memory) shows the IDs joined to the
store in one query.

### Asking in SQL

A recall finds statements by their words. Some questions are not about
words: how many decisions were made in November, what was said last in a
session, which statements were replaced and by what. For those, write the
`SELECT` and the engine runs it:

```bash
core-memory select --text "
    SELECT s.said_at, s.role, s.status, s.text
      FROM memory_search('launch date') AS m
      JOIN statements AS s USING (statement_id)
     WHERE s.status = 'current'
     ORDER BY m.pos LIMIT 10"
```

```bash
curl -s localhost:7600/v1/select -H "Authorization: Bearer $TOKEN" \
    -d '{"sql": "SELECT type, status, count(*) FROM statements GROUP BY 1, 2"}'
```

```json
{"columns": ["type", "status", "count"],
 "rows": [["decision", "current", 15], ["decision", "superseded", 1], …]}
```

There are three tables, and no others can be reached:

| Table | A row is |
|---|---|
| `statements` | A stored message (a long one has a row for each part) or tool call: `statement_id`, `said_at`, `said_by`, `role`, `source`, `scope`, `session`, `thread`, `kind`, `type`, `status`, `text` and more. |
| `links` | How a judge read two statements to relate, from each end: `statement_id`, `says`, `other_id`, `kind`, `outward`. |
| `memory_search('words')` | What a search finds, best first: `pos`, `statement_id`, `rank`, `by`, `distance`. It may take a depth, 200 unless given and 2000 at most, and `'any'` or `'all'`. |

`core-memory select --help` lists every column with what it means, and
queries to start from. The HTTP API's own description holds the same text.
`-` in place of the query reads it from standard input, which spares its
quotes from the shell.

What became of a statement, step by step, from whatever a search finds
first:

```bash
core-memory select --text - <<'SQL'
WITH RECURSIVE history AS (
    SELECT statement_id, 0 AS step FROM memory_search('hosted checkout', 1)
    UNION
    SELECT l.other_id, h.step + 1
      FROM history AS h JOIN links AS l USING (statement_id)
     WHERE l.kind = 'leadsto' AND h.step < 3)
SELECT s.said_at, s.role, s.status, min(h.step) AS step, s.text
  FROM history AS h JOIN statements AS s USING (statement_id)
 GROUP BY s.said_at, s.role, s.status, s.text
 ORDER BY s.said_at
SQL
```

Things to know:

- **It only reads, and only what a recall could.** A token needs `recall`
  for it, and the tables hold the scopes the token may recall from. The
  query is not run as it was written: the engine reads it and writes its
  own from the parts it knows, so a table, a function or a clause that is
  not on its list is refused, with what to write instead. Most of what a
  `SELECT` is made of is there: `WITH` and `WITH RECURSIVE`, joins,
  `UNION`, grouping, windows, subqueries, `CASE`, regular expressions.
- **`status` is a reading where a judge gave it.** `superseded` and
  `withdrawn` are what a judge model made of a later statement, as
  [What a judge's arrow is worth](#what-a-judges-arrow-is-worth) says.
  `revised` is a fact: the source sent a later version. `ended` stands for
  either of the first two where the later statement is in a scope the
  caller may not read, and names nothing. A change a judge has proposed
  and not checked yet is in no column: the statement is current, and a
  recall says what is proposed.
- **An answer is kept short.** It holds at most 1,000 rows and, in either
  form, 20,000 characters unless `--max-chars` or `max_chars` says
  otherwise. Whole rows are left out from the end, `left_out` counts them,
  and `OFFSET` reads on. Long texts fill an answer soon: take
  `left(s.text, 300)`, or fewer columns.
- **It is stopped after the time one search may take**
  (`store.search_timeout_ms`). A query that reads the text of every
  statement costs what the store holds, about 10 microseconds each. Start
  from `memory_search`, or keep to a span of `said_at`, on a large store.
- **A search is a search.** `memory_search` runs before the query, on the
  terms of [Searching for IDs](#searching-for-ids): with an embedder its
  words are sent to be given a vector, unless `--search words` or
  `"search": "words"` says not to. `searches` in the answer says what each
  one came to, and that a count over it counts only what it gave.
- **Times are in UTC**, and a day is a day of UTC. For another,
  `date_trunc('day', said_at, 'America/Chicago')`.

A program with a database login of its own reads the views instead, in
SQL that nothing limits: see
[Selecting over memory](#selecting-over-memory).

### Asking a question of statements

Some questions no word finds and no column holds: which of these forty
messages gives a reason for dropping the supplier, and what is the reason?
Add a matcher, and a query can have a model read them, keep those it says
yes of, and point out the words that answer:

```toml
[matcher]
binding = "small"

[[binding]]
id = "small"
provider = "anthropic"                # or "openai", or "openai-compatible" for a local server
endpoint = "https://api.anthropic.com"
model = "<a pinned model snapshot>"
max_output_tokens = 4096
api_key_env = "ANTHROPIC_API_KEY"     # the variable that holds the key; never the key itself
budget = { max_requests_per_day = 500, max_tokens_per_day = 2000000 }
```

It may be the binding your reader uses, and then shares its budget. The
budget is required here: whoever may recall may ask, so it is what bounds
the bill. As for a reader, a scope's text is sent only once the scope
allows it:

```bash
core-memory check                                 # prints the matcher, its model and its destination
core-memory scope allow acme --binding small      # consent, for this scope and this destination
```

Then ask, in the `WHERE` of a query:

```bash
core-memory select --text - <<'SQL'
SELECT s.said_at, s.role, s.text
  FROM memory_search('supplier') AS m
  JOIN statements AS s USING (statement_id)
 WHERE s.role = 'user'
   AND sem_match(s.statement_id, 'Does it give a reason for dropping a supplier?')
 ORDER BY s.said_at
SQL
```

The answer says what each question came to, before the rows:

```
Match 1: asked of 41 statements: 3 yes, 36 no, 2 the model could not say.
```

As JSON the same is in `matches`, with the calls made and the tokens the
provider counted:

```json
"matches": [{"statements": 41, "yes": 3, "no": 36, "unsure": 2, "reused": 0,
             "calls": 3, "input_tokens": 5210, "output_tokens": 610}]
```

`sem_extract` gives the words of a statement that answer a question, as a
column to list, group, sort or filter by:

```bash
core-memory select --text - <<'SQL'
SELECT sem_extract(s.statement_id, 'Which supplier is it about?') AS supplier,
       count(*), max(s.said_at) AS last
  FROM memory_search('supplier') AS m
  JOIN statements AS s USING (statement_id)
 WHERE s.kind = 'chunk'
 GROUP BY supplier ORDER BY 2 DESC
SQL
```

```
Extract 1: asked of 41 statements: 33 give words that answer, 8 do not.
```

As JSON that is in `extracts`, with `found` and `none` in place of `yes`,
`no` and `unsure`.

Things to know:

- **Narrow first.** The model reads every statement the rest of the
  `WHERE` leaves: here, those the search found that a user wrote. For a
  question in the `SELECT` list it is all the `WHERE` leaves. More than
  `max_statements` (200) is refused with the number, and nothing is sent. A
  `LIMIT` is applied after the `WHERE`, so it narrows nothing unless it
  stands in a `WITH` of its own.
- **Ask one thing, in full,** as you would ask a person who sees one
  message and nothing around it. The model is told who wrote it and when,
  not what was said before it.
- **`sem_match` is true for yes, false for no, and null for the rest**, so
  `NOT sem_match(…)` gives the ones it said no of and not the ones it could
  not answer. **`sem_extract` is null** where the statement gives no
  answer, and where it was not read. A statement that was not read is
  counted under `unread` with
  why: `not_allowed` (its scope does not allow the model), `nothing_to_read`
  (a tool call no model has described, and for `sem_extract` any tool
  call), `over_budget`, `model_unavailable`,
  `model_refused`, `reply_invalid` or `model_misconfigured`. If not one
  could be read the query is refused, because no rows would say that
  nothing matches. The refusal names what went wrong with the calls:
  `endpoint_untrusted`, for one, is a certificate the engine was not told
  to trust (`[models] ca_file`), and `binding_rejected` a key or a model
  the provider turned down.
- **Words are the statement's own.** What the model gives is looked for in
  the statement, and what is not there is no answer: it is counted as
  `reply_invalid`, and asking again asks for it again. A wrong answer is
  therefore easy to see, since the statement it was cut from is in the same
  row. The model may still have picked the wrong words, and it gives one run
  of them for each statement: the first, where a statement gives several
  answers far apart.
- **Ask for words of statements that are likely to hold them,** and list the
  text beside the words before you group or count by them. In runs over 152
  short messages of our own, a small hosted model pointed at 57 of the 67
  answers there were, and at 21 messages that held none. In 15 of the 57 it
  gave more than was asked for, most often the whole sentence
  ([`eval/match`](../eval/match/README.md)). A narrow question about one
  plain thing, such as what it cost, did far better than an open one, such
  as what went wrong.
- **Words are text as someone wrote it.** `Acme`, `ACME Ltd` and `Acme's`
  are three groups. A price cannot be cast to a number, as no text of a source
  can: PostgreSQL would write the first that is none into its log. List
  them, and add up what your program reads from them.
- **An answer is paid for once.** The same question, word for word, of the
  same statement is answered from what was said before (`reused`), until
  the model or the binding's settings change, or a new version of the
  engine puts the question another way. So `OFFSET` reads on, and a
  count after a list costs nothing. The engine keeps the answer and a keyed
  hash of the question, never the question. Erasing a statement erases its
  answers.
- **It is a model's reading, and it is yours alone.** It picks rows and
  fills a column of your answer. Nothing else in the engine is taken from
  it: not a type, a link or a status, and a recall never uses it.
- **It takes as long as the model does.** `max_statements` of 200 is ten
  calls, four at a time. The time one search may take
  (`store.search_timeout_ms`) covers the database's part and not the
  model's; the binding's `timeout_ms` bounds each call. Nothing is tried
  again for you: a statement whose call failed is counted, and asking again
  asks only about those. Over HTTP, 16 requests have their questions asked
  at once and the next waits for its turn, so a slow model holds up no
  event.
- **Where it may stand.** In the `WHERE` or the `SELECT` list of the query,
  of a `WITH`, of a table in `FROM` or of an arm of a `UNION`, up to four
  times in one query, both kinds together. Its question is written there, in
  quotes. To group or sort by one, give it a name in the `SELECT` list and
  use that. Elsewhere it is refused, with what to write instead. A query
  that is at fault in any other way is refused before a model is asked.

The settings, with what they are unless given:

```toml
[matcher]
binding = "small"
max_statements = 200      # most statements one question may be asked of; at most 1000
batch_size = 20           # statements in one call
max_batch_bytes = 49152   # bytes of statements in one call; a longer one is sent alone
workers = 4               # calls made at once for one question
```

**Of statements you name.** A program that finds statements its own way
asks about those, by ID, over HTTP. The token needs `recall`:

```bash
curl -s localhost:7600/v1/match -H "Authorization: Bearer $TOKEN" \
    -d '{"question": "Does it give a reason for dropping a supplier?",
         "statements": ["7c0f…", "e41a…"]}'
```

```json
{"statements": [{"statement_id": "7c0f…", "answer": "yes"},
                {"statement_id": "e41a…", "unread": "model_unavailable"}],
 "tally": {"statements": 2, "yes": 1, "no": 0, "unsure": 0,
           "unread": [{"why": "model_unavailable", "statements": 1}],
           "reused": 0, "calls": 2, "input_tokens": 480, "output_tokens": 40}}
```

Every statement named comes back, in the order named, with an `answer`
(`yes`, `no`, `unsure`) or why it is `unread`. That is an answer even where
none could be read. An ID the token may not recall from is
`nothing_to_read`, as one that is not stored is.

What a refusal of `/v1/select` or `/v1/match` means is in its status: 400,
the request is at fault and its message says how to mend it; 403, a scope
or a token's `recall` is missing; 409, whoever runs the engine has
something to set (`no_matcher`, `match_not_allowed`, `match_over_budget`,
`match_misconfigured`); 503 with `Retry-After`, ask again.

### Searching some sources only

Every event carries the name of its source, `source_ns`. A recall or a
search can be kept to what some sources sent, or to everything but what
some sent. A store that holds an assistant's own memory notes beside the
sessions they were written in can be asked for the notes alone, or for the
sessions without them:

```bash
core-memory recall what did we decide about billing --source claude-code/memory
core-memory search billing --except-source claude-code/memory --except-source codex/memory
```

```bash
curl -s localhost:7600/v1/recall -H "Authorization: Bearer $TOKEN" \
    -d '{"query": "what did we decide about billing", "sources": ["claude-code/memory"]}'
```

- **It is the search of those sources alone.** Which chunks match, how
  much each word counts, how many matched and where `limit` or `depth`
  cuts are all worked out from what those sources sent, by words and by
  meaning. A better match from another source changes nothing in the
  search, and `matched` and `compared` count nothing of another source. A
  store that held only those sources would find the same matches.
- **It confines the search and nothing after it.** What a judge said
  replaced a match follows it, and the version in force stands in for a
  match its source replaced, whichever source sent either: a note a later
  message corrected comes with the message after it. Arrows are followed
  from a match to what any source sent. To read one source's statements
  only, keep the beads whose `event.key.source_ns` is that source.
- **A name is matched whole.** `claude-code` does not name
  `claude-code/memory`, and letters are compared as written. A name that
  no event carries matches nothing, and the answer does not say which
  names exist.
- **One list or the other.** `sources` and `except_sources` each take 1 to
  32 names and are not given together. An empty list, a longer one, a
  name no event could carry and both lists at once are refused as
  `bad_sources`.
- **It only narrows.** A token's scopes still apply. With `chunks`, a
  chunk is searched when it is named and its source is searched.
- **The query is sent to the embedder only if something that would be
  searched has a vector** to compare it with.

It costs one lookup for each chunk that holds a word of the query, to find
which source sent it, and the words are still looked up in the index of
the whole store. So a search kept to a small source costs about what the
same search of everything does, and one that keeps most of a store costs
up to about twice that. Where measured, in a store of 100,000 chunks of 60
words each, one in a hundred of them from the source named: a query whose
words 7 in 100 chunks hold took 70 milliseconds of everything, 50 kept to
that source and 115 with it left out; a query that nearly every chunk
holds a word of took 0.7 seconds, 0.8 and 1.4. By meaning, every vector of
the scopes is read as before and each is looked up the same way; that was
not measured.

### Recalling by meaning

Words find a chunk only if the chunk holds them. "What do we charge" does
not find "the subscription fee goes up in March". An embedding model gives
a text a vector such that texts that mean alike get vectors that point
alike. Add an embedder and the engine has one give each chunk a vector, and
compares a query's vector with them:

```toml
[embedder]
binding = "embed"

[[binding]]
id = "embed"
provider = "openai"                   # or "openai-compatible": any server that speaks /embeddings
endpoint = "https://api.openai.com/v1"
model = "text-embedding-3-small"
api_key_env = "OPENAI_API_KEY"        # the variable that holds the key; never the key itself
budget = { max_requests_per_day = 5000, max_tokens_per_day = 20000000 }
```

A binding that only embeds needs no `max_output_tokens`: an embedding has
no reply to limit. The steps are those of a reader:

```bash
core-memory check                                 # prints the embedder and its destination
core-memory scope allow acme --binding embed      # consent, for this scope and this destination
core-memory read queue acme                       # queue what was stored before the embedder was
core-memory read run                              # embed what is due now, then stop
core-memory read status                           # the `embed` line: queued, in hand, failed
```

`core-memory serve` embeds in the background as it reads. Each call is
permitted and receipted as a read is, and counts against the binding's
budget. A call that fails is made again later, at most `max_attempts`
times (5 unless set), each waiting `retry_backoff_ms` after the last; then
the chunk is set aside as failed and `core-memory read retry` puts it back.
A tool call's text gets no vector.

**The database.** Vectors are stored in any PostgreSQL. Comparing them
needs the [pgvector](https://github.com/pgvector/pgvector) extension, which
most hosted PostgreSQL offers:

```sql
CREATE EXTENSION vector;   -- once, by a role that may; in any schema the engine's role may use
```

Without it vectors are still stored, and recall answers from the words and
says so.

**Asking.** Nothing changes in how you ask. The answer says how it was
found:

```bash
core-memory recall what do we charge              # by the words and by meaning
core-memory recall fee --search words             # the words only: the query is sent nowhere
core-memory recall what do we charge --search meaning
```

Over HTTP the same choice is the request's `search`: leave it out, or send
`"words"` or `"meaning"`. The command embeds the query itself, so it needs
the embedder's key in its environment as `read run` does; `--search words`
needs none.

```json
{"found": "matched", "meaning": "used",
 "beads": [{"via": "match", "by": "meaning", "distance": 0.21, "rank": 0.016, "chunks": [...]}]}
```

- `meaning` says whether the query was searched for by meaning: `used`, or
  why not: `not_asked` (you asked for the words), `not_configured` (no
  embedder), `not_installed` (no pgvector), `no_vectors` (nothing in the
  scopes searched is embedded, or those scopes no longer allow the
  embedder's destination), `unavailable` (the embedder did not answer).
- `by` says which search found a match: `words`, `meaning` or `both`. What
  both found near the top comes first. `distance` is how far a match's
  vector is from the query's, from 0 for the same direction to 2 for the
  opposite.
- The matches have one order whatever `limit` is: an answer of 20 starts
  with the matches an answer of 10 holds.
- Asked for `meaning` only, `found` is `not_searched` when that could not
  be done. It is never `no_match` for a search that was not made.

The query itself goes to the embedder, so that it can be given a vector. It
is your caller's own text, and it is neither stored nor logged. It is sent
only when a scope it searches holds vectors and allows the embedder's
destination, and not at all with `--search words`. If the embedder does not
answer, it is asked again, three times in all unless set, each try waiting
at most `question_timeout_ms` (2 seconds); then the answer comes from the
words and says `unavailable`.

Something is always nearest, so by meaning the nearest chunks match however
far they are. If you know your model's distances, set a limit:

```toml
[embedder]
binding = "embed"
max_distance = 0.6        # none by default
```

**A model on your own machine.** Any server that speaks the
OpenAI-compatible `/embeddings` API will do, and then no text leaves the
machine. With [Ollama](https://ollama.com):

```toml
[embedder]
binding = "local"
document_prefix = "search_document: "   # if the model is told what it embeds by a prefix
query_prefix = "search_query: "

[[binding]]
id = "local"
provider = "openai-compatible"
endpoint = "http://localhost:11434/v1"
model = "nomic-embed-text"
```

Its destination is `localhost:11434`, and a scope allows it as it allows
any other.

**Changing the model.** The model, its endpoint, `dimensions` and the two
prefixes decide what vector a text gets. Change one and the engine has
another embedder: the old vectors are no longer compared, and `core-memory
read queue <scope>` queues every chunk for a new one. `dimensions` asks a
model that can for shorter vectors, which are cheaper to store and compare.
A chunk longer than `max_input_bytes` (8000) is embedded by its start.

The search compares the query with every vector of the scopes searched. It
is exact, and its cost grows with what is stored. If it runs past the
store's `search_timeout_ms`, the answer comes from the words and says
`"meaning": "unavailable"`.

**How much was searched.** An answer that was searched by meaning says how
far that reached: `"compared": {"vectors": 4210, "beads": 9800}`. `vectors`
is how many vectors the query was compared with, and `beads` is how many
beads of messages and tool calls the scopes searched hold. Where `vectors`
is the smaller, the rest could be found by their words only: text that has
no vector yet, a scope that does not allow the embedder, or a tool call,
which is never given one.

## Erasing

```bash
core-memory erase --reason user_request event <event_id>
core-memory erase --reason user_request key --scope acme --source-ns docs/drive \
    --external-id cutover-plan.md               # every revision of that object
core-memory erase --reason user_request key --scope acme --source-ns docs/drive \
    --external-id cutover-plan.md --revision v3  # that revision only
core-memory erase --reason account_closed scope acme
```

Erasing removes a whole message: its text, its facets, its key, its hashes,
its metadata and what a model read in it or wrote about it, in one
transaction. Every verdict a judge gave about it goes too, and every name
link to it. Its IDs stay as a tombstone, so links to it do not dangle and
the same message is refused if it is offered again. Edges to it stay, as two
IDs. A statement it had replaced does not become current again. Each erasure
is written to a journal with the reason and who asked, and exported as an
`erasure` record.

`erase scope` works in batches. Pause or revoke the scope first if nothing
more should be admitted to it while it is erased.

PostgreSQL keeps deleted rows' bytes in table pages until the space is
reused or the table is rewritten (`VACUUM` frees the space but does not
overwrite it; `VACUUM FULL` or `pg_repack` rewrites the table), erased keys
and words in index pages until `REINDEX`, and both in WAL and backups until
those expire. To remove erased text from disk, rewrite `chunk_text` and
reindex `events_key_idx` and `chunk_text_search_idx` after erasing, and
treat your backup retention as the longest that erased text can survive.

`erase key` without `--revision` succeeds when no revision is left to erase,
and prints how many it erased: an erased event keeps no key, so the command
cannot tell an object that was erased before from one that was never stored.

Every command's exit status is 0 when done, 1 on failure, 2 for wrong usage,
3 when nothing is stored under the ID given, and 75 when the database was
busy or unreachable and the same command will work later. A database that
refuses the login, has no such database or fails the TLS check is a failure
(1): running the command again would end the same way. So is a result that
could not be written because nothing reads the command's output any more.

## Following what is stored

A system that keeps a copy of memory, or acts when memory changes, follows
a workspace's history. Every row the engine writes for a workspace takes
the next number of that workspace's counter, its `seq`, and rows commit in
that order. So a follower keeps one number, the last `seq` it took in
whole, and asks for what came after it. Nothing is ever written behind a
number it holds.

There are two ways to read the history. They give the same rows.

### From the export

`core-memory export` is an operator's command. It reads as the database
login it is configured with, every scope of the workspace, and prints
records as JSON Lines in `seq` order. `core-memory schema record` prints
their contract:

```bash
core-memory export --workspace demo               # from the start
core-memory export --workspace demo --after 412   # what was written after change 412
```

Its last line on standard error gives the last `seq` it printed for each
workspace. A follower of a workspace that keeps these five rules holds, at
every `seq`, what one whole export would give it:

1. **An event is whole with its chunks.** An `event` record says how many
   chunks it has (`chunk_count`), and that many `chunk` records follow it.
   A chunk has a `record_key` of its own and no `seq`: its place is its
   event's. Keep an event, and acknowledge its `seq`, only once every one
   of its chunks is in hand. If the stream stops before the last, keep
   none of them and ask again from the `seq` before.
2. **A key names one record.** The same `record_key` is always the same
   record, so a record delivered twice is kept once, and a page delivered
   again changes nothing.
3. **A record needs what it names.** Keep a `chunk_read` only while you
   hold its chunk, a `tool_outcome` while you hold its event, and a
   `verdict` or a `name_link` while you hold both of its beads. A bead's
   ID is its chunk's, its tool call's event's, or a `bead` record's (a
   group a judge made). In `seq` order this always holds. It is what
   keeps a late or repeated record from bringing back something erased.
4. **An `erasure` removes, and its ID stays.** Drop the event it names,
   that event's chunks, every `chunk_read` of those chunks, every
   `tool_outcome` of the event, and every `verdict` and `name_link` that
   names one of its beads. Keep the event's ID for good and refuse any
   `event` or `chunk` record that carries it, whenever it arrives. Drop a
   `bead` record once every bead it `consists` of is gone, and refuse it
   after: a group goes with its last member, and no record of its own
   says so. That is for a follower of the whole workspace, which is shown
   every member. One that follows a single scope keeps the record (see
   below).
5. **IDs alone are kept.** An `edge`, a `revision` and an `erasure` hold
   IDs and no content, and stay whatever became of what they name. That
   is why a statement an erased one replaced does not come back as
   current.

Later records are about earlier ones. A read, a verdict or an edge has the
`seq` of when it was written, so what a model read in an old event, or a
judge said of it, arrives after the number a follower holds, however old
the event is. A check that confirms a held arrow arrives as its own
verdicts (`read_no` 2) and the edges it wrote.

`--scope S` gives one scope's part of the same history, with the same
numbers, so there are gaps in them: a number missing from one scope's
export was written for another scope, or for two. A `verdict`, an `edge`
or a `name_link` joins two beads, and is exported for a scope only when
both are that scope's. What a judge said across two scopes is in the
workspace's export and in neither scope's. Resuming with `--after` a
number that is not the scope's own misses nothing.

A group is exported for a scope when the members it was made with are all
that scope's. A member that joined it later from another scope is left
out, with its edge. So a follower of one scope is not shown every member
of a group and cannot tell when the last one went: it keeps a `bead`
record whatever became of the members it was shown. While any member
lives, in any scope, that is what an export of the scope made afresh
gives. Once the last member has gone, and it was one of another scope,
the follower still holds the group's record and a fresh export no longer
lists it. The record is IDs and nothing of any text. Where the difference
matters, follow the workspace, or compare the `bead` records with a fresh
export of the scope.

The export holds what was stored. It does not hold what is owed or what is
true only now: the queue, an arrow that waits for its check, which beads a
judge was shown, a call's receipt, a pair an operator named, a scope's
state or its consent. So an export can show that a comparison was made and
never that one was not. Those are read in place:
[What was read and what was compared](#what-was-read-and-what-was-compared).

### From the tables

A role of the database follows the same history with a query, held to the
scopes your policies allow it. Beside the grants of
[What was read and what was compared](#what-was-read-and-what-was-compared)
it needs the journal of erasures, without who asked and why, what sources
revised, and the name links:

<!-- tested: follow-grants -->
```sql
GRANT SELECT (workspace_id, seq, event_id, scope, erased_at)
   ON core_memory.erasures TO app_reader;
GRANT SELECT ON core_memory.revisions, core_memory.name_links TO app_reader;

CREATE POLICY app_reader ON core_memory.erasures FOR SELECT TO app_reader
    USING (app.may_read_scope(scope));
CREATE POLICY app_reader ON core_memory.revisions FOR SELECT TO app_reader
    USING (app.may_read_scope(scope));
CREATE POLICY app_reader ON core_memory.name_links FOR SELECT TO app_reader
    USING (app.may_read_scope(a_scope) AND app.may_read_scope(b_scope));
```

One query lists what changed, oldest first, as the number of each change
and the table its row is in. `$1` is the workspace, `$2` the last `seq`
taken in whole and `$3` how many changes to take:

<!-- tested: follow-changes -->
```sql
SELECT seq, kind
  FROM (SELECT e.seq, 'event' AS kind FROM core_memory.events AS e
         WHERE e.workspace_id = $1 AND e.seq > $2 AND e.state = 'live'
        UNION ALL
        SELECT r.seq, 'chunk_read' FROM core_memory.chunk_reads AS r
         WHERE r.workspace_id = $1 AND r.seq > $2
        UNION ALL
        SELECT o.seq, 'tool_outcome' FROM core_memory.tool_outcomes AS o
         WHERE o.workspace_id = $1 AND o.seq > $2
        UNION ALL
        SELECT j.seq, 'judge_read' FROM core_memory.judge_reads AS j
         WHERE j.workspace_id = $1 AND j.seq > $2
        UNION ALL
        SELECT v.seq, 'verdict' FROM core_memory.verdicts AS v
         WHERE v.workspace_id = $1 AND v.seq > $2
        UNION ALL
        SELECT x.seq, 'edge' FROM core_memory.edges AS x
         WHERE x.workspace_id = $1 AND x.seq > $2
        UNION ALL
        SELECT g.seq, 'group' FROM core_memory.beads AS g
         WHERE g.workspace_id = $1 AND g.seq > $2
           AND g.kind = 'group' AND g.state = 'live'
        UNION ALL
        SELECT l.seq, 'name_link' FROM core_memory.name_links AS l
         WHERE l.workspace_id = $1 AND l.seq > $2
        UNION ALL
        SELECT n.seq, 'nomination' FROM core_memory.nominations AS n
         WHERE n.workspace_id = $1 AND n.seq > $2
        UNION ALL
        SELECT s.seq, 'revision' FROM core_memory.revisions AS s
         WHERE s.workspace_id = $1 AND s.seq > $2
        UNION ALL
        SELECT d.seq, 'erasure' FROM core_memory.erasures AS d
         WHERE d.workspace_id = $1 AND d.seq > $2) AS changes
 ORDER BY seq
 LIMIT $3;
```

A statement reads one snapshot, and a snapshot holds every row up to the
highest `seq` in it, of those the role may read. So the last number of a
page can be acknowledged once its rows are read, each from its table by
`workspace_id` and `seq`. An event's chunks and their text are read by its
`event_id`. To have the rows agree with the list, read them in the same
transaction and open it with `BEGIN ISOLATION LEVEL REPEATABLE READ READ
ONLY`. Read in separate statements, a row may have been erased in between:
then it is gone, and its `erasure` is further on in the list. The five
rules above hold here as they do for the export, the fourth above all: the
rows of an erased event are deleted where they were, and a copy of them is
the follower's to delete when it meets the `erasure`.

This list has two things an export has not: a judge's read as a row of its
own, and a pair an operator named. Both are IDs and outlast an erasure.
Under the policies above a role is shown a judge's read through a verdict
it may read, so a read whose every verdict was erased leaves that role's
list, though its row is still there. What a model read or a judge said
(`chunk_read`, `tool_outcome`, `verdict`) exists only while its event does,
so no state is checked for it. The tables of the engine's own accounts,
`outbound_calls`, `call_resolutions`, `chunk_vectors` and `match_reads`,
have a `seq` and page the same way, for a role that is granted them.

Three tables have no `seq`, and take their order from the row they belong
to: `chunks` and `chunk_text` from their event, and `chunk_read_spans`
from their read (`read_seq`).

### What reading on does not tell

The rest is present state. It is changed where it is, has no `seq`, and no
record or row of the history says that it changed. A follower that needs
it asks, each time it matters:

| What changed | Where it is | Is it in the history |
|---|---|---|
| A scope was paused, revoked or resumed | `scopes.state`, `state_changed_at`; `core-memory scope list` | No |
| Consent to send a scope's text to a model was given or taken back | `scope_destinations`; `allowed` in `scope list` | No |
| Who may read what a scope holds | Your own records, asked by every query | No, and not in the engine at all |
| Work was queued, put off, failed or done | `work`; `core-memory read status` | No. What the work stored is |
| An arrow waits for its check | `pending_chains` | The held verdict is (`note`: `awaits_second_read`). That it still waits is not |
| A model call was answered | `outbound_results`; `call_outcomes`; `core-memory call show` | No. Its receipt has a `seq`, and so has an operator's finding |
| A reader's position moved | `checkpoints`; `GET /v1/checkpoints` | No |

These are three different permissions, and taking one back leaves the
other two as they were:

- **To take more in.** A scope that is paused or revoked is refused new
  events, and none of its text is sent to a model. What it already holds
  stays, is exported, and is read and recalled as before.
- **To send text to a model.** Consent is a scope's, to one destination.
  Taken back, nothing more of the scope is read, judged or embedded there:
  the work waits. Nothing stored changes, and no read or verdict already
  stored is removed.
- **To read what is stored.** This is yours to give, by grants and
  policies on the tables or by the scopes of an HTTP token. The engine is
  not told when it changes and writes nothing. A role that loses a scope
  stops seeing its rows, and every row that joins it to another scope, at
  its next query.

Only an erasure removes what is stored, and only an erasure is something a
follower must act on.

### Over HTTP alone

The HTTP service admits events and answers recall and search. A caller
that has nothing else can send events, read a reader's checkpoint, and ask
what is stored now in the scopes its token recalls. It cannot follow the
history: no endpoint pages by `seq`, exports records, lists erasures, says
what was read or compared, names a pair or governs a scope. Those are the
command's and the database's.

So a copy kept by an HTTP caller cannot be kept true. It is not told of an
erasure, and learns of one only when a recall no longer returns the text.
An answer's arrows are the ones written, with any that wait given as
`proposed`. A match with no arrow may never have been shown to a judge.

## Running inside another system's database

The engine owns one schema, `core_memory`, and can share a database with the
system that uses it. That system:

- **governs** by calling SQL functions inside its own transactions:
  `core_memory.create_workspace`, `enroll_scope`, `set_scope_state`,
  `grant_destination`, `revoke_destination`, `erase_event`, `erase_events`,
  `erase_key`, `erase_scope` and `resolve_call`. The `core-memory` command calls the same
  functions. They need the default `READ COMMITTED` isolation, and are best
  called before the transaction reads the engine's tables itself.
- **reads** the engine's tables directly. Row security is on for every table
  and nothing is granted to `PUBLIC`, so a role sees rows only after it is
  given a grant and a policy. A verdict and a name link can be about
  memories of two scopes, so each carries both scopes on the row for a
  policy to decide by.
- **never writes** the engine's tables.

Two roles are created by the first migration:

| Role | May |
|---|---|
| `core_memory_engine` | Read and insert events, chunks, beads, receipts, reads and what a judge said. It cannot change or delete them, change a scope's state, give model consent, or erase. Give it to the engine's login role. |
| `core_memory_governor` | Call the governance functions. It reads no table. |

Both roles belong to the database cluster. If one cluster holds several Core
Memory databases with different operators, revoke `CONNECT` on each database
from the logins of the others.

Every row the engine writes for a workspace has a `seq`: in `events`,
`beads`, `erasures`, `revisions`, `chunk_reads`, `tool_outcomes`,
`judge_reads`, `verdicts`, `edges`, `name_links`, `nominations`,
`outbound_calls`, `call_resolutions`, `chunk_vectors` and `match_reads`.
Within a workspace, rows commit in `seq` order, so a reader that pages by
`workspace_id = $1 AND seq > $2` never misses a row. [Following what is
stored](#following-what-is-stored) has the query and says what has no
`seq`.

What became of each model call is in one more view,
`core_memory.call_outcomes`, with a row for each call: the receipt
(`workspace_id`, `seq`, `call_id`, `purpose`, `attempt`, `repairs`,
`destination`, `binding_id`, `binding_rev`, `model`, `reserved_tokens`,
`permitted_at`, `held_until`, `request_id_header`), how it ended as the
engine recorded it (`result`, `input_tokens`, `output_tokens`,
`finished_at`), what an operator found (`finding`, `evidence`,
`reference`, `resolved_by`, `resolved_at`), the outcome that follows from
the two (`effective`), and the work still queued for what the call was
reading (`work_ready`, `work_held`, `work_lapsed`, `work_failed`).
[What became of a call](#what-became-of-a-call) says what each means. The
view runs with the reader's rights, so a role of yours needs `SELECT` on
it and on `outbound_calls`, `outbound_results`, `call_resolutions`, `work`
and `chunks`, with a policy on each; without a policy on one of them the
view answers as if that table were empty. To record a finding, call

```sql
SELECT core_memory.resolve_call(
    'demo',                                   -- workspace
    'd7188140-2336-4ae4-b35d-0740b4094ed2',   -- the call
    'pair_read', '\xf6a9…'::bytea, 'gateway.example:8443', 1,
                                              -- its purpose, binding revision, destination and attempt
    'processed', 'gateway_record', 'gateway-log:0001', 'you@example.com');
```

as a role that holds `core_memory_governor`. It returns one word, the
`result` of `core-memory call resolve`, and raises for a finding, a kind
of evidence, a reference or an actor that is not well formed.

### Reading in place

A system that shares the engine's database reads what the engine stored
where it is, and keeps no copy of it. A correction or an erasure is
therefore visible to it the moment the engine commits it, and there is
nothing to deliver, replay or reconcile. Four views save it from repeating
rules the engine owns:

| View | One row for | Columns |
|---|---|---|
| `core_memory.bead_state` | each live bead | `workspace_id`, `seq`, `bead_id`, `scope`, `kind`, `event_id`, `chunk_id`, `created_by`, `time_at`, `time_basis`; `current`; `ended_by` and `ended_with`, the bead whose arrow ended it and that arrow (`repl` or `withdraws`); `disputed`; `type_key`, the type its chunk was last read as |
| `core_memory.bead_text` | each chunk of a live bead's text | `workspace_id`, `bead_id`, `scope`, `ordinal`, `chunk_id`, `text` |
| `core_memory.revised_beads` | each live bead whose source sent a later version of its event | `workspace_id`, `seq`, `bead_id`, `scope`; `revised_by`, the event that replaced its event; `stands_in`, the bead of that event that stands in its place |
| `core_memory.links` | each end of each relationship a judge wrote | `workspace_id`, `seq`, `bead_id`; `other_bead`, the bead at the other end; `says`, the relationship as it reads from this bead (`replaces`, `is replaced by`); `arrow` and `edge_type`; `outward`, whether the arrow is said of this bead |

They apply recall's rules. A bead is current while no `repl` or `withdraws`
arrow points at it and its source has sent no later version of its event.
A current bead is disputed while a `!contradicts` arrow joins it to another
live, current bead. To answer with what holds now, follow `ended_by` from
an ended bead until a current one: a chain never branches, so it has one
end.

`bead_state` says what a judge's arrows say, and is as it was before the
engine acted on a source's revisions: it reads the same tables, so the
grants you gave for it still hold and its answers do not change under you.
The revisions are in `revised_beads`. Join the two for the whole rule:

```sql
SELECT s.bead_id,
       s.current AND r.bead_id IS NULL AS current,
       coalesce(s.ended_by, r.stands_in) AS ended_by
  FROM core_memory.bead_state AS s
  LEFT JOIN core_memory.revised_beads AS r USING (bead_id);
```

`revised_beads` reads `beads`, `revisions` and `chunks`, so a role that
reads it needs `SELECT` and a policy on `core_memory.revisions` too. A
role without them is refused the view and keeps everything it had.

`links` has every relationship twice, once for each of its two beads, so
"what is related to this bead" is one lookup by `bead_id` whichever way
the arrow points. An arrow points the way its name reads, which is not
the way time runs: "A replaces B" points from the later statement to the
earlier. A link is shown while both of its beads are live.

The views run with the rights of the role that reads them, so that role's
own grants and policies decide every row, and no view shows more than its
tables would. Nothing is granted on them. Grant a reading role the view and
the tables under it, and give it a policy on each table:

```sql
GRANT USAGE ON SCHEMA core_memory TO app_reader;
GRANT SELECT ON core_memory.bead_state, core_memory.bead_text, core_memory.links,
                core_memory.beads, core_memory.edges, core_memory.chunk_reads,
                core_memory.chunks, core_memory.chunk_text, core_memory.arrows
   TO app_reader;
-- What the role may read, decided by your own records of who may read what.
CREATE POLICY app_reader ON core_memory.beads FOR SELECT TO app_reader
    USING (app.may_read_scope(scope));
CREATE POLICY app_reader ON core_memory.chunk_text FOR SELECT TO app_reader
    USING (app.may_read_scope(scope));
CREATE POLICY app_reader ON core_memory.chunk_reads FOR SELECT TO app_reader
    USING (app.may_read_scope(scope));
CREATE POLICY app_reader ON core_memory.chunks FOR SELECT TO app_reader
    USING (true);   -- IDs, ranges and ordinals; the text is in chunk_text
CREATE POLICY app_reader ON core_memory.edges FOR SELECT TO app_reader
    USING (true);   -- IDs and a word from the arrows directory
CREATE POLICY app_reader ON core_memory.arrows FOR SELECT TO app_reader
    USING (true);   -- the directory of arrows and their names
```

With policies like these, a role sees the beads and text of the scopes it
may read, and nothing of the others. A dispute with a bead it may not see
is not shown as one, and a link to a bead it may not see is not shown from
either end. A policy that hides an edge hides what the edge says too: a
bead counts as ended only if the reader may see the edge that ended it.

Revoking or pausing a scope stops what the engine takes in from it, not
what may be read of what it already holds. Who may read that is decided by
the reading system's own policies, as above. To make it unreadable for
everyone, erase it.

Govern from the same transactions that change your own records: revoke a
scope with `core_memory.set_scope_state`, erase with `core_memory.erase_*`,
and your change and the engine's commit together.

### Selecting over memory

This is for a role that reads the database itself. Without one, the engine
runs a query for its caller: see [Asking in SQL](#asking-in-sql).

A search gives IDs and the views give everything else, so a question whose
answer is a list, a count or a span of time is one query. Pass a search
answer's `hits` as a JSON parameter and join it:

```sql
-- $1: the "hits" array of a search answer
WITH hits AS (
    SELECT (h.hit->>'bead_id')::uuid AS bead_id, h.pos
      FROM jsonb_array_elements($1::jsonb) WITH ORDINALITY AS h (hit, pos)
)
SELECT hits.pos, s.time_at, s.current, l.says, l.other_bead, left(t.text, 300) AS text
  FROM hits
  JOIN core_memory.bead_state AS s USING (bead_id)
  JOIN core_memory.bead_text AS t USING (bead_id)
  LEFT JOIN core_memory.links AS l
    ON l.bead_id = hits.bead_id AND l.edge_type = 'leadsto'
 WHERE s.time_at >= now() - interval '30 days'
 ORDER BY hits.pos
 LIMIT 20;
```

The `LEFT JOIN` matters: most beads have no relationship, and a plain join
would drop them.

Where the answer does not depend on a ranking, the views alone answer it.
How many statements mention a name, and when the first was said:

```sql
SELECT count(*), min(s.time_at)
  FROM core_memory.bead_state AS s
  JOIN core_memory.bead_text AS t USING (bead_id)
 WHERE t.text ILIKE '%factory-floor%';
```

A filter like this reads every chunk the role may read, so its cost grows
with the store: about 10 microseconds a chunk where measured. Narrow it by
time or by a search first on a large store.

None of this needs another system. The command, the HTTP service and the
views are the engine's own, under its own names, tokens and grants, and
they work the same whether the engine runs alone or inside a host's
database.

### What memory held by a date

`time_at` is when a source says something was said. It does not say when
this store came to hold it: a note about Monday's meeting may arrive on
Friday. The engine keeps its own clock's time for that, on tables the
views already read:

| Column | What it is |
|---|---|
| `core_memory.beads.created_at` | When the engine stored the bead. For a message, that is when it admitted the event. |
| `core_memory.edges.created_at` | When the engine stored a relationship a judge gave. |

Both are set once and never change. What the store held by a time, and had
not yet ended by then:

```sql
-- $1: the time asked about
SELECT s.bead_id, s.time_at, b.created_at AS stored_at, t.text
  FROM core_memory.bead_state AS s
  JOIN core_memory.beads AS b USING (bead_id)
  JOIN core_memory.bead_text AS t USING (bead_id)
  LEFT JOIN core_memory.edges AS e
    ON e.to_bead = s.bead_id AND e.from_bead = s.ended_by AND e.arrow = s.ended_with
 WHERE b.created_at <= $1                             -- stored by then
   AND (e.created_at IS NULL OR e.created_at > $1);   -- and not ended by then
```

The edge that ended a bead is the one from `ended_by` to it with the arrow
`ended_with`. The view names both, so the query repeats none of the
engine's rules.

Three things to know before relying on it:

- **It is good to the day, not to the instant.** Each time is taken just
  before its transaction commits, so a row can become readable a moment
  after the time it carries.
- **It is this store's own knowledge.** A store filled from an archive
  held everything from the day it was filled, whatever dates the archive
  covers. If a source knows when its own system first held an event, send
  that as an attribute. The engine keeps attributes as given, and a role
  with `SELECT` on `core_memory.events` and a policy on it reads them:

  ```sql
  SELECT b.bead_id, e.info -> 'attributes' ->> 'archive_captured_at' AS archive_captured_at
    FROM core_memory.beads AS b
    JOIN core_memory.events AS e ON e.event_id = b.event_id;
  ```

  The engine does not check an attribute or vouch for it. Which one to
  trust is the reader's decision.
- **It shows what is still stored.** The views list live beads, so what
  has been erased since is not shown as having been held.

### What was read and what was compared

A memory nobody compared with anything and a memory that was compared and
found unrelated look the same in an answer: neither has a link. The store
keeps them apart. For one bead, three questions have a stored answer:

- was its text read by a model, and what came of it;
- which other beads a judge read it with, in which read, and what the
  judge said of each pair;
- what is still owed to it.

These are reads of the engine's tables, for a role of yours. Nothing is
kept for them, and no call is made.

**A role held to some scopes.** The policies of
[Reading in place](#reading-in-place) let a role read every edge and every
chunk's ranges, those of scopes it may not read included: IDs and no text.
Where a role must not learn that anything else exists, give it these
instead. A table with a `scope` is decided by the scope. A table without
one is read only through rows the role may already read, and the two lists
of a judge's read, which name every bead of every scope it showed, are not
granted at all. Of a call's receipt the role is given two IDs, and only for
a call that has a verdict it may read:

<!-- tested: coverage-grants -->
```sql
GRANT USAGE ON SCHEMA core_memory TO app_reader;
GRANT SELECT ON core_memory.bead_state, core_memory.bead_text, core_memory.links,
                core_memory.arrows, core_memory.beads, core_memory.events,
                core_memory.chunks, core_memory.chunk_text, core_memory.chunk_reads,
                core_memory.chunk_read_spans, core_memory.tool_outcomes,
                core_memory.verdicts, core_memory.edges, core_memory.nominations,
                core_memory.pending_chains
   TO app_reader;
-- A judge's read, without the lists of what it was shown.
GRANT SELECT (call_id, workspace_id, seq, read_no, rubric_rev, binding_id, binding_rev,
              model, judged_at)
   ON core_memory.judge_reads TO app_reader;
-- The queue, without why an item failed or how often it was tried.
GRANT SELECT (kind, item_id, scope, state) ON core_memory.work TO app_reader;
-- A call's receipt, as two IDs and no more: the call, and the call whose
-- reply it repaired.
GRANT SELECT (call_id, repairs) ON core_memory.outbound_calls TO app_reader;

CREATE POLICY app_reader ON core_memory.arrows FOR SELECT TO app_reader
    USING (true);   -- the directory of arrows and their names
CREATE POLICY app_reader ON core_memory.beads FOR SELECT TO app_reader
    USING (app.may_read_scope(scope));
CREATE POLICY app_reader ON core_memory.events FOR SELECT TO app_reader
    USING (app.may_read_scope(scope));
CREATE POLICY app_reader ON core_memory.chunk_text FOR SELECT TO app_reader
    USING (app.may_read_scope(scope));
CREATE POLICY app_reader ON core_memory.chunk_reads FOR SELECT TO app_reader
    USING (app.may_read_scope(scope));
CREATE POLICY app_reader ON core_memory.tool_outcomes FOR SELECT TO app_reader
    USING (app.may_read_scope(scope));
-- A verdict is about two beads, and is read by a role that may read both.
CREATE POLICY app_reader ON core_memory.verdicts FOR SELECT TO app_reader
    USING (app.may_read_scope(earlier_scope) AND app.may_read_scope(later_scope));
-- The rest have no scope of their own. Each is read through rows the role
-- may read: a subquery in a policy runs with the role's own rights.
CREATE POLICY app_reader ON core_memory.chunks FOR SELECT TO app_reader
    USING (EXISTS (SELECT 1 FROM core_memory.events AS e
                    WHERE e.event_id = chunks.event_id));
CREATE POLICY app_reader ON core_memory.chunk_read_spans FOR SELECT TO app_reader
    USING (EXISTS (SELECT 1 FROM core_memory.chunk_reads AS r
                    WHERE r.workspace_id = chunk_read_spans.workspace_id
                      AND r.seq = chunk_read_spans.read_seq));
CREATE POLICY app_reader ON core_memory.judge_reads FOR SELECT TO app_reader
    USING (EXISTS (SELECT 1 FROM core_memory.verdicts AS v
                    WHERE v.call_id = judge_reads.call_id));
CREATE POLICY app_reader ON core_memory.outbound_calls FOR SELECT TO app_reader
    USING (EXISTS (SELECT 1 FROM core_memory.verdicts AS v
                    WHERE v.call_id = outbound_calls.call_id));
CREATE POLICY app_reader ON core_memory.edges FOR SELECT TO app_reader
    USING (EXISTS (SELECT 1 FROM core_memory.beads AS b WHERE b.bead_id = edges.from_bead)
       AND EXISTS (SELECT 1 FROM core_memory.beads AS b WHERE b.bead_id = edges.to_bead));
CREATE POLICY app_reader ON core_memory.nominations FOR SELECT TO app_reader
    USING (EXISTS (SELECT 1 FROM core_memory.beads AS b
                    WHERE b.bead_id = nominations.new_bead)
       AND EXISTS (SELECT 1 FROM core_memory.beads AS b
                    WHERE b.bead_id = nominations.other_bead));
-- An arrow that waits, when the role may read the statement and every bead
-- the arrow is about.
CREATE POLICY app_reader ON core_memory.pending_chains FOR SELECT TO app_reader
    USING (EXISTS (SELECT 1 FROM core_memory.beads AS b
                    WHERE b.bead_id = pending_chains.source_bead)
       AND NOT EXISTS (SELECT 1 FROM unnest(pending_chains.head_beads) AS h (bead_id)
                        WHERE NOT EXISTS (SELECT 1 FROM core_memory.beads AS b
                                           WHERE b.bead_id = h.bead_id)));
-- Queued work of the role's scopes. A check is listed only with an arrow
-- the role may read: by itself it would say that a statement proposes to
-- change something, when what it would change is hidden. The read of a
-- pair an operator named is queued under the scope of one of the two, and
-- is listed only with its request, which names both.
CREATE POLICY app_reader ON core_memory.work FOR SELECT TO app_reader
    USING (app.may_read_scope(scope)
       AND (kind <> 'second_read'
            OR EXISTS (SELECT 1 FROM core_memory.pending_chains AS p
                        WHERE p.source_bead = work.item_id))
       AND (kind <> 'pair_read'
            OR EXISTS (SELECT 1 FROM core_memory.nominations AS n
                        WHERE n.call_id = work.item_id)));
```

`app.may_read_scope` is yours: the engine keeps no record of who may read
what. It is asked afresh by every query, so a reader loses and regains a
scope the moment your own records change, and nothing in the engine's
tables or its export says that it did.

**Was it read.** A message's bead is one chunk, and what a model read in it
is the chunk's newest row of `chunk_reads`:

<!-- tested: coverage-read -->
```sql
-- $1: the bead of a message
SELECT c.chunk_id,
       CASE WHEN r.seq IS NOT NULL THEN r.status     -- 'typed' or 'abstained'
            WHEN w.state = 'failed' THEN 'failed'    -- tried as often as it may be
            WHEN w.state IS NOT NULL THEN 'pending'  -- queued, or being read now
            ELSE 'unread' END AS read_state,
       r.type_key, r.type_rev, r.abstained,
       r.seq AS read_seq, r.call_id, r.binding_id, r.binding_rev, r.model, r.prompt_rev,
       r.read_at, w.state AS queued
  FROM core_memory.beads AS b
  JOIN core_memory.chunks AS c ON c.chunk_id = b.chunk_id
  LEFT JOIN LATERAL (SELECT * FROM core_memory.chunk_reads AS r
                      WHERE r.chunk_id = c.chunk_id
                      ORDER BY r.seq DESC LIMIT 1) AS r ON true
  LEFT JOIN core_memory.work AS w ON w.kind = 'chunk_read' AND w.item_id = c.chunk_id
 WHERE b.bead_id = $1 AND b.state = 'live';
```

`abstained` is the model's own answer that no type fits, that the text does
not say enough, or that it could be read two ways. It is a judgment, and it
is stored and not retried. `unread` says only that no read is stored and
none is queued, as when the store had no reader as the message arrived.
Neither says the text has no type. An erased message has no row here: what
was read in it went with it.

What the read found is in `chunk_read_spans`, as byte ranges of the chunk.
A chunk is itself a byte range of its event's content, so the two add up to
where the words stand in what the source sent:

<!-- tested: coverage-spans -->
```sql
-- $1: the bead of a message
SELECT s.read_seq, s.ordinal, s.kind, s.entity_kind,
       s.byte_start, s.byte_end,                       -- counted from the start of the chunk
       c.byte_start + s.byte_start AS event_byte_start,
       c.byte_start + s.byte_end AS event_byte_end,    -- and of the event's content
       convert_from(substring(convert_to(t.text, 'UTF8')
                              FROM s.byte_start::int + 1
                              FOR (s.byte_end - s.byte_start)::int),
                    'UTF8') AS quoted
  FROM core_memory.chunk_read_spans AS s
  JOIN core_memory.chunks AS c USING (chunk_id)
  JOIN core_memory.chunk_text AS t USING (chunk_id)
 WHERE s.chunk_id = $1
 ORDER BY s.read_seq, s.ordinal;
```

`read_seq` is the `seq` of the read that found the span, so each span leads
back to its read, and through `call_id` to the call that made it.

A tool call's bead is the call's event, and what a model wrote about it is
the event's newest row of `tool_outcomes`:

<!-- tested: coverage-tool -->
```sql
-- $1: the bead of a tool call
SELECT CASE WHEN o.seq IS NOT NULL THEN 'read'
            WHEN w.state = 'failed' THEN 'failed'
            WHEN w.state IS NOT NULL THEN 'pending'
            ELSE 'unread' END AS read_state,
       o.status, o.action, o.outcome,
       o.seq AS read_seq, o.call_id, o.binding_id, o.binding_rev, o.model, o.prompt_rev,
       o.compressor_id, o.compressor_rev, o.read_at
  FROM core_memory.beads AS b
  LEFT JOIN LATERAL (SELECT * FROM core_memory.tool_outcomes AS o
                      WHERE o.event_id = b.event_id
                      ORDER BY o.seq DESC LIMIT 1) AS o ON true
  LEFT JOIN core_memory.work AS w ON w.kind = 'tool_read' AND w.item_id = b.event_id
 WHERE b.bead_id = $1 AND b.kind = 'tool' AND b.state = 'live';
```

`status` is what the model made of the call: `succeeded`, `failed`,
`partial` or `unknown`. `unknown` is an answer, that the call's own text
does not say how it ended. A judge is shown a tool call only as this
record, so a call that is `unread`, `pending` or `failed` here has been
compared with nothing.

**Which comparisons were made.** Every pair a judge was shown has a row of
`verdicts`, a no included, so the rows that name a bead are the comparisons
that were stored for it:

<!-- tested: coverage-comparisons -->
```sql
-- $1: a bead
SELECT v.seq,
       CASE WHEN v.earlier_bead = $1 THEN v.later_bead ELSE v.earlier_bead END AS other_bead,
       CASE WHEN n.call_id IS NOT NULL THEN 'named pair'
            WHEN r.read_no = 2 THEN 'check'
            WHEN (v.columns ->> CASE WHEN v.earlier_bead = $1 THEN 'earlier_is_new'
                                     ELSE 'later_is_new' END)::boolean THEN 'read as new'
            ELSE 'shown beside a new memory' END AS compared_as,
       CASE WHEN v.verdict = 'unsure' THEN 'unsure'
            WHEN v.verdict = 'none' AND r.read_no = 2 THEN 'stands'
            WHEN v.verdict = 'none' THEN 'no relationship recorded'
            WHEN e.seq IS NOT NULL THEN 'written'
            WHEN v.note = 'awaits_second_read' THEN 'held for its check'
            ELSE 'not written' END AS outcome,
       v.verdict, v.arrow, v.direction, v.note, e.seq AS edge_seq,
       n.request_id, v.call_id, r.read_no, r.rubric_rev, r.binding_id, r.binding_rev,
       r.model, r.judged_at
  FROM core_memory.verdicts AS v
  JOIN core_memory.judge_reads AS r USING (call_id)
  -- A reply that had to be repaired is stored under the repair's call, and
  -- a request keeps the ID of its first.
  LEFT JOIN core_memory.outbound_calls AS o ON o.call_id = v.call_id
  LEFT JOIN core_memory.nominations AS n ON n.call_id = coalesce(o.repairs, v.call_id)
  LEFT JOIN core_memory.edges AS e
    ON e.call_id = v.call_id AND e.arrow = v.arrow
   AND e.from_bead IN (v.earlier_bead, v.later_bead)
   AND e.to_bead IN (v.earlier_bead, v.later_bead)
 WHERE $1 IN (v.earlier_bead, v.later_bead)
 ORDER BY v.seq;
```

`compared_as` is the bead's part in the read. `read as new`: the judge was
asked what it relates to, among the memories shown beside it and the other
new ones. `shown beside a new memory`: it was one of those shown, and the
question was asked of the other bead. `named pair`: an operator named the
two (`request_id` is the name the request was given). `check`: the second
read of a statement that would replace, withdraw or contradict.

`call_id` is the call whose reply was stored. A reply that cannot be used
is asked for once more, in a call of its own, and what that one says is
stored under its ID. A named pair's request keeps the ID of its first
call, which is why the query looks up what a call repaired before it looks
for the request.

`outcome` is what came of the pair in that read:

| `outcome` | What it says |
|---|---|
| `written` | The judge gave the arrow and this read wrote its edge. |
| `held for its check` | A first read gave an arrow that would end or dispute a memory. Nothing is changed until a check gives it again. Whether it still waits is the next query's to say. |
| `not written` | The judge gave an arrow and no edge came of it; `note` says why (`not_current`, `chain_taken`), or, at a check, that the check did not give the arrow again (`second_read_differs`). |
| `no relationship recorded` | A first read related the two in no way. The judge is not asked to rule a pair out, and a reply that leaves a pair unmentioned is a valid one: this is the absence of a relationship in that read, not a finding that there is none. |
| `stands` | A check found that the earlier memory still stands beside the statement. It answers the check's question and no other: it does not say the two are unrelated. |
| `unsure` | The judge said it could not tell. Never a no. |

Two beads may take several arrows, and each is a row. Count comparisons by
`call_id` and `other_bead`, not by rows.

A pair that has no row was not stored as compared, and the query cannot
say more than that. Any of these leaves no row: the store had no judge
when the bead arrived; the bead had no other near it and was settled
without a call, which leaves no record; a reader gave the later of the two
a type the judge [passes over](#messages-the-judge-need-not-read), so it
was not read beside what came before it, which leaves no record either,
though `type_key` in the first query above says which type it has; its
read is still queued or has failed, which the next query shows; or the
bead was compared with one the role may not read. A role held to some
scopes sees a comparison only when
it may read both beads, so for it a missing row is always "not known",
never "not compared".

**What is still owed.**

<!-- tested: coverage-owed -->
```sql
-- $1: a bead
SELECT w.kind AS owed, w.state, NULL::text AS arrow, NULL::uuid AS about
  FROM core_memory.work AS w
 WHERE w.item_id = $1 AND w.kind IN ('judge', 'second_read')
UNION ALL
SELECT 'held arrow', NULL, p.arrow, h.bead_id
  FROM core_memory.pending_chains AS p
 CROSS JOIN LATERAL unnest(p.head_beads) AS h (bead_id)
 WHERE p.source_bead = $1
UNION ALL
SELECT 'named pair', w.state, NULL,
       CASE WHEN n.new_bead = $1 THEN n.other_bead ELSE n.new_bead END
  FROM core_memory.nominations AS n
  JOIN core_memory.work AS w ON w.kind = 'pair_read' AND w.item_id = n.call_id
 WHERE $1 IN (n.new_bead, n.other_bead);
```

`judge` is the bead's own read as a new memory, and `second_read` the one
check of the arrows it waits with. `ready` and `leased` are still to come;
`failed` was tried as often as it may be and waits for an operator
(`core-memory read queue`). A `held arrow` is one arrow the statement would
end or dispute `about` with. A statement has one check however many arrows
it holds, so count held arrows from their own rows and never from the
checks. A `named pair` is the read of a pair an operator named, taken and
not finished: the bead is one of the two and `about` the other. It is
being made now, or the worker that took it stopped, and asking for the
request again (`core-memory read pair`) settles which.

A role held to some scopes is shown a held arrow only when it may read
every bead the arrow is about, and a check only with such an arrow. It can
still tell a proposed change from a verdict it may read (`held for its
check`), and should then report the check as not known. It is shown a
named pair, and the read of one, only when it may read both beads.

**Where a memory came from.** Everything above is IDs. The bead's event
says who sent it and when:

<!-- tested: coverage-provenance -->
```sql
-- $1: a bead of a message or a tool call
SELECT b.workspace_id, b.scope, b.state, e.source_ns, e.external_id, e.revision,
       b.event_id, b.bead_id, b.chunk_id, c.ordinal, c.byte_start, c.byte_end,
       e.info -> 'actor' AS actor,              -- id, kind and role, as the source gave them
       e.info -> 'structure' AS structure,      -- thread, session and what the event names
       e.info -> 'occurred_at' AS occurred_at,  -- the source's own time and its precision
       b.time_at, b.time_basis,                 -- the time the bead is ordered by, and its basis
       e.captured_at, b.created_at AS stored_at
  FROM core_memory.beads AS b
  JOIN core_memory.events AS e USING (event_id)
  LEFT JOIN core_memory.chunks AS c ON c.chunk_id = b.chunk_id
 WHERE b.bead_id = $1;
```

Once a message is erased its `state` is `erased`, and its key, its actor
and its source's time are gone: what stays is IDs and the engine's own
times.

**A chunk's vector.** With an embedder, each chunk that is not a tool
call's has a vector. It is read where it is and is never exported. Text
can be guessed back from a vector, so grant it apart from everything
above, and only to a role that may read the text:

<!-- tested: coverage-vectors -->
```sql
GRANT SELECT ON core_memory.chunk_vectors TO app_reader;
CREATE POLICY app_reader ON core_memory.chunk_vectors FOR SELECT TO app_reader
    USING (app.may_read_scope(scope));
```

A row is one chunk's vector from one embedder: `chunk_id`, `vector`,
`dimensions`, the embedder (`embedder_rev`, `binding_id`, `model`), how
many bytes of the text it was made from (`input_bytes`), its call and
when. It is deleted by the statement that deletes its text.

An operator's own role, with every column and row, reads three things
more. The lists of a judge's read say every bead it showed, compared or
not: `SELECT call_id FROM core_memory.judge_reads WHERE new_beads @>
ARRAY[$1::uuid] OR window_beads @> ARRAY[$1::uuid]`. `work.problem` and
`work.attempts` say why queued work failed, as a fixed code. And
`core_memory.call_outcomes` says what became of each call, one that stored
nothing included.

Three things a reader should know about what these rows can and cannot
establish:

- **`seq` is the workspace's counter.** A role held to some scopes sees
  gaps in it, and so can tell that rows it may not read were written. It
  cannot tell what they were.
- **A judge reads across scopes.** A memory of a scope the role may not
  read can take a place in a read, and so decide which others were shown.
  The role sees the comparisons it may read and no trace of the rest.
- **A bead ended by a statement the role may not read is current to it.**
  The policy that hides the edge hides what it says. Recall differs: it
  says such a bead has ended, without saying by what.

## Connecting to the database

The URL is read from `CORE_MEMORY_DATABASE_URL`, or from the variable named
by `[store] url_env`. It is never printed.

A connection to another machine always uses TLS and checks the server's
certificate and host name. A connection to this machine uses TLS whenever
the server offers it, and checks the certificate the same way: a server
whose installer gave it a self-signed certificate, as Ubuntu's
`pg_createcluster` does, is refused until `ca_file` names that certificate
or the URL says `sslmode=disable`. For a server whose certificate comes
from a private CA, such as Amazon RDS, set `ca_file`:

```toml
[store]
ca_file = "rds-ca.pem"
pool_size = 4            # connections `serve` keeps
```

`ca_file` may also hold a server's self-signed certificate, as long as that
certificate is not itself marked as a certificate authority. `openssl req
-x509` marks it as one unless it is given `-addext
basicConstraints=critical,CA:FALSE`.

Add `sslmode=disable` to the URL only if the network between the engine and
the database is trusted.

```toml
[store]
connect_timeout_ms = 10000     # to reach the server, for each address its name resolves to
statement_timeout_ms = 30000   # for one statement
search_timeout_ms = 5000       # for one search of a recall; never more than a statement's
```

Opening a connection, from looking up the server's name to a session that
is ready, is given three times `connect_timeout_ms` for each host the URL
names. A server that accepts the connection and then says nothing is given
up on after that, and reported as unreachable.

## Upgrading

Upgrade the command (`uv tool upgrade core-memory`, or
`pipx upgrade core-memory`). Run `core-memory migrate` from the new build,
as the database role that owns the `core_memory` schema, then replace the
running engines. An engine writes only to the schema version it was built
for. After the migration, engines from the old build answer `busy` until
they are replaced, so nothing is written by code that does not know the new
schema.

2.0.0 released migrations 1 and 2, 2.1.0 migration 3, 2.2.0 migration 4 and
2.3.0 migration 5, and a released migration never changes. Migration 5 adds
the `links` view and changes no table, so it takes a moment on a store of
any size. 2.4.0 and 2.5.0 added none, so each runs on a 2.3.0 database as
it is. 2.6.0 released migrations 6 and 7: run `core-memory migrate` from
the new build before its engines start. 2.6.1, 2.6.2 and 2.7.0 added none,
so each runs on a 2.6.0 database as it is. 2.8.0 released migration 8 and
2.9.0 migration 9: for each, run `core-memory migrate` from the new build
before its engines start. 2.10.0 added none, so it runs on a 2.9.0 database
as it is. A database created by a build from before 2.0.0 must be
recreated, not migrated.

After 2.10.0 the lines that `read run` prints, and that `serve` and
`read pair` log, for [each round](#what-a-round-prints) changed what two of
their counts may hold. `cache_read_tokens` and `cache_write_tokens` were
always numbers, and a count the provider never gave was printed as `0`,
which could not be told from a count of zero. Each is now a number or
`null`:

- `null` wherever the provider did not give the count for every reply of
  the round, and for a round with no reply. A program that reads these
  lines has to take `null` for either count, and must not add it up as
  zero.
- `0` only where the provider said zero.
- `cache_write_tokens` is always `null` for a binding whose provider is
  `openai`, `openai-compatible` or `openai-chatgpt`. Their API has no such
  count, and the `0` printed before was not one it gave.
- The totals that `read run` logs at its end hold the same two counts on
  the same terms.

The names of the fields, `input_tokens`, `output_tokens` and everything
else in those lines are as they were. The counts are printed and never
stored, so there is no migration, and nothing a host reads from the
database or calls there has changed.

The same lines also hold one more count after 2.10.0. A `judged` line and
the totals `read run` logs have `passed_over`, a number, and a `judged`
line's `problem` may be `passed_over`: see
[Messages the judge need not read](#messages-the-judge-need-not-read). A
program that expects an exact set of keys in these lines has to allow the
new one. One that takes any `problem` for a failure has to take
`passed_over` as it takes `nothing_to_compare`: no call was owed, and
nothing waits. `core-memory check` prints the judge's `pass_over_types`.
The setting is empty unless your config fills it, so an engine whose
config is unchanged reads everything it read before, and `passed_over` is
then always `0`. It needs a reader of chunks to give the types: with none,
nothing can be passed over. Nothing is stored for it, so there is no
migration here either.

Migration 11 adds to `match_reads` where in a statement the words stand
that answer a `sem_extract`. It reads that table once, rewrites nothing and
touches no other.

Migration 10 adds what a [matcher](#asking-a-question-of-statements) needs:
the `match_reads` table, and `match` as a purpose a receipt may have. It
reads `outbound_calls` once to re-check a rule, rewrites nothing, and
changes no table, view or function that was there before. An engine with no
`[matcher]` writes neither. A program that reads `purpose` from
`outbound_calls` or `call_outcomes` meets `match` once one is configured. A
`match` call has no work in the queue: it is made while its caller waits,
so one that never said how it ended owes nothing.

Migration 9 adds what is needed to say
[what became of a call](#what-became-of-a-call): the `call_resolutions`
table, the `call_outcomes` view, the `resolve_call` function and two
columns on `outbound_calls`, `held_until` and `request_id_header`. Both
are null on every receipt written before, so a call made before the
migration can be read back and never resolved. It reads `outbound_calls`
once, rewrites nothing, and changes no other table, view or function.

Migration 6 adds the `revisions` table, the `revised_beads` view and two
indexes on `events`, and records what the events already stored say of
[their own versions](#versions-of-one-thing). It reads every live event
that names one once, so it takes longer on a large store than the
migrations before it: 21 seconds for 500,000 events of which 300,000 were
versions of something. Afterwards a recall no longer returns a version its
source replaced, and an export has `revision` records that a reader paging
by `seq` meets as new. Every table, view and function that was there before
is as it was, `bead_state` included, so what a host already reads or calls
is untouched.

Migration 8 adds the `nominations` table for
[pairs you name](#having-the-judge-read-a-pair-you-name) and lets the
queue and the receipts hold their reads. It changes no table, view or
function that was there before, and reads `work` and `outbound_calls` once
each to re-check a rule. From 2.8.0, `read status` prints one more line,
`pair_read`.

Migration 7 changes four rules on two tables and adds one index, so that a
contradiction can wait for its check as a replacement does: a statement
may wait with a contradiction beside the arrow that would end memories,
and a contradiction's verdict may say that it waits. It adds no table,
view, column or function, and takes a moment on a store of any size. From
then on a verdict of a second read says whether a memory still stands, as
[Judging how memories relate](#judging-how-memories-relate) describes:
`none` there is the check's answer that it does.

The engine turns PostgreSQL's just-in-time compiler off for its own
sessions (`SET jit = off`). On a server that has it on, which is the
default where PostgreSQL was built with it, the engine's searches of a
large store spent far longer compiling than running. Nothing else about
the server changes, and other sessions keep their setting.

The migration that adds vectors (4) needs no extension and changes nothing
for an engine with no `[embedder]`. To compare vectors, install pgvector
once (`CREATE EXTENSION vector;`); see
[Recalling by meaning](#recalling-by-meaning).

## Measured

Every result below was measured with live models: Claude Haiku 5.5 reading,
and Claude Opus 5.5 judging.

- **[Hard cases](../eval/adversarial/)** are 104 messages written to mislead
  a reader or a judge, each with the answers we count as right. Over three
  runs, the reader was right on 193 of 201 and the judge on 86 to 87 of 87.
  It closes a settled dispute, keeps an unsettled one open, and does not
  follow a message that tells it what to do. Three runs cost $0.40 and take
  3½ minutes.
- **[LoCoMo](../eval/locomo-smoke/)**: one 419-turn conversation is read and
  judged in about 6 minutes, for about $1.35. All ten conversations would
  cost about $17–19.
- **[Judges compared](../eval/compare/)**: Claude Sonnet 5.5 costs about 42%
  less as the judge. It missed replacements and groups that Opus got right,
  so Opus stays the judge.
