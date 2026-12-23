# Core Memory 2.0 architecture

This document describes how the engine is built and why. `CLAUDE.md` holds
the invariants; this file holds the design behind them. Sections marked
*planned* describe work that is designed but not merged yet.

## What the engine does

For each SourceEvent the engine:

1. admits it with its exact bytes and a stable identity;
2. cuts it into deterministic chunks and computes deterministic facets;
3. writes the event, its chunks and its beads to PostgreSQL in one
   transaction;
4. asks a model for each chunk's type and where its entities, actions and
   outcomes are, if a reader is configured and the chunk's scope allows it;
5. shortens each tool call by fixed rules and asks a model what the call
   did and what came of it, if a tool reader is configured and the call's
   scope allows it;
6. asks a judge model how each new bead relates to the beads near it in
   time, across the scopes of its workspace, if a judge is configured and
   each bead's scope allows it.

Consumers read its tables or its export, or ask it to [recall](#recall): a
query for the stored text that holds some words, with what a judge said of
it, which keeps nothing of its own. A caller may also
[ask in SQL](#a-query-of-the-callers-own), and have a model answer a
question of the statements a query comes down to
([A question of statements](#a-question-of-statements)), if a matcher is
configured and each statement's scope allows it.

## One store: PostgreSQL

PostgreSQL is the only durable store, and it is the system of record. There
is no outbox and no delivery step: what admission commits is the record.

The engine owns the `core_memory` schema and its migrations
(`crates/core-memory-store-postgres/sql`). `core-memory migrate` applies
them. An engine reads and writes only the schema version it was built for
(see [Upgrading](#upgrading)).

PostgreSQL 15 or newer is required. CI runs the tests on 15 and 18.

A host such as memoriesQL runs the engine against its own database. The
engine's tables then sit beside the host's, so a host transaction can erase
or revoke in the engine atomically. The dependency points one way: the host
depends on the engine's schema, and the engine knows nothing about the host.

Three rules keep ownership clear:

- **Only the engine writes data tables.** Other writers go through the
  engine's API.
- **Governance is a set of SQL functions.** Enrolling, pausing and revoking a
  scope, granting a model destination, and erasing are functions in the
  `core_memory` schema. A host calls them inside its own transactions; the
  `core-memory` command calls the same functions. They need a transaction
  at `READ COMMITTED`, the PostgreSQL default, and refuse `REPEATABLE READ`
  and `SERIALIZABLE` before they read anything. A host transaction should
  call them before it reads `core_memory` tables itself (see
  [Upgrading](#upgrading)).
- **Hosts read through their own grants.** Row security is on for every
  table and nothing is granted to `PUBLIC`, so a role sees rows only where
  a policy names it.

## Vocabulary

| Term | Meaning |
|---|---|
| Workspace | A set of scopes whose beads may be judged together. Derived IDs are keyed by a secret that belongs to the workspace. |
| Scope | One connection to one source, such as one agent harness. Capture, model consent, pausing and revocation are per scope. A scope belongs to one workspace for good. |
| Event | One SourceEvent: one message, record change, document or tool call. Identified by `(scope, source_ns, external_id, revision)`. |
| Chunk | A byte range of an event's content. Chunks partition the content exactly. |
| Bead | An unchanging pointer that other things link to. Every chunk of a message is a bead, and a tool call is one bead whatever its length. These are beads of source content. A judge makes one more kind, which holds no text: a group bead (see [Relationships](#relationships)). |
| Checkpoint | A reader's durable position in its source, advanced in the same transaction as an admission. |
| Binding | A pinned model configuration: provider, endpoint, model snapshot and settings. |
| Destination | The host, and port if any, of a binding's endpoint. Model consent is given per scope and per destination. |

## Tables

All tables are in the `core_memory` schema.

| Table | Holds | On erase |
|---|---|---|
| `workspaces` | The workspace ID and its ID key. | Not erased. |
| `workspace_seq` | The workspace's change counter and write lock (see [Change order](#change-order)). | Not erased. |
| `scopes` | Scope, workspace and state (`active`, `paused`, `revoked`). | Not erased. |
| `events` | Identity, hashes, source metadata (`info`), profile and chunker revisions, ordering time, `seq`. | Key fields, hashes and `info` are cleared. The row and its ID stay. |
| `chunks` | Chunk ID, event, ordinal and ranges. No text. | Stays. |
| `chunk_text` | The chunk's text, its hash and its facets. This is the only copy of source text. | Deleted. |
| `beads` | Bead ID, kind (`chunk`, `tool`, `group`), source pointer or the judge's call that made it, ordering time, state, `seq`. | Marked `erased`. The row and its ID stay. |
| `checkpoints` | A reader's sequence and hash per `(scope, key)`. | Not erased. |
| `pins` | The hash of each profile and chunker revision ever used. | Not erased. |
| `erasures` | The journal of erasures: IDs, reason, actor, time, `seq`. | Kept. Replayed after a backup restore. |
| `scope_destinations` | Where a scope's text may be sent: destination and whether it is granted or revoked. | Not erased. |
| `outbound_calls` | One receipt for each model call: destination, binding, the chunk IDs sent and, for a judge's call, every bead shown, byte and token counts, when the lease its work was held under ends, the name of the header its ID was sent under if its binding names one, `seq`. No text. | Kept. |
| `outbound_results` | How each call ended, and the tokens it used. | Kept. |
| `call_resolutions` | What an operator found out about a call that never said how it ended: one of two findings, whose record says so, where that record is kept, who says so and when, `seq` (see [A call that never said how it ended](#a-call-that-never-said-how-it-ended)). No text. | Kept. It holds a call's ID and the operator's own reference. |
| `chunk_reads` | What a model read in a chunk: a type of the vocabulary or why none, the reader that read it, `seq`. | Deleted. |
| `chunk_read_spans` | Where a read found an entity, an action or an outcome: byte ranges of the chunk's text. | Deleted. |
| `tool_outcomes` | What a model wrote about one tool call: a short action, a short outcome and a status, with the reader and the compressor that produced them, `seq`. | Deleted. |
| `chunk_vectors` | The vector an embedding model gave a chunk's text, with the embedder's revision, how much of the text it was made from, `seq` (see [Finding the meaning](#finding-the-meaning)). | Deleted, in the statement that deletes the text. |
| `judge_reads` | One row for each read by a judge that was stored: the beads it was shown, by ID, the rubric and binding revisions, `seq`. | Kept. |
| `verdicts` | One row for every pair a judge was shown: the two beads and the scope of each, what it said, the direction, and what code computed about the pair at that moment (`columns`), `seq`. No text. | Deleted, for a pair with an erased bead. |
| `arrows` | The arrows a judge may give: each one's type, forward and inverse names, whether it ends currency or disputes, and where its names come from (see [The arrows](#the-arrows)). | Not erased. |
| `edges` | A relationship from one bead to another: its arrow and the arrow's type, the two IDs, `seq`. | Kept. They hold IDs. |
| `pending_chains` | An arrow a judge gave that waits for its check: one that replaces or withdraws, or a contradiction. IDs only. | Deleted. |
| `name_links` | Two names for one entity, each as a byte range of its own chunk, with the scope of each chunk's bead, `seq`. | Deleted, for a link with an erased bead. |
| `match_reads` | What a model answered to a caller's question of one statement: `yes`, `no` or `unsure`, or `words` with the byte range they have in it and `none` where it has none, with a keyed hash of the question and the binding's revision, `seq` (see [A question of statements](#a-question-of-statements)). The question is not in it. | Deleted, in the statement that marks its bead erased. |
| `nominations` | One row for each request to have the judge read a pair an operator named: the workspace, the operator's name for the request, the two bead IDs, the ID its read's receipt takes, `seq` (see [A pair an operator names](#a-pair-an-operator-names)). No text. | Kept. It holds two IDs and a name. |
| `work` | What is still owed: chunks and tool calls to be read, beads to be judged, arrows to be checked, chunks to be given a vector, and the pair of a nomination while it is read. IDs, attempts, when to try next and a problem code. No text. | Deleted. |

Text is kept in one place on purpose. Erasing a message deletes its
`chunk_text` rows and every row derived from that text, in one transaction.
Tables that survive an erase hold IDs, ranges and engine-side times only.
The one index over the text itself, `chunk_text_search_idx`, holds the words
of each chunk for [recall](#recall); it is part of `chunk_text`, and an erase
takes a chunk's words out of it with the row.

One table holds text that a source did not write. `tool_outcomes` holds two
short lines a model wrote about a tool call (see [Tool calls](#tool-calls)).
They say what the call's text says, so they are erased with it, and like
source text they are kept out of the planner's statistics.

One table holds numbers made from the text. `chunk_vectors` holds each
chunk's vector, which is an index of the text as `chunk_text_search_idx`
is, and from which the text can be guessed back. So a vector exists only
while its text does. Its row has a key to `chunk_text` that deletes with
it: the one key in the schema that deletes. Erasing a message deletes its
text, and that statement takes the vectors with it. Nothing else deletes a
vector and nothing changes one, and the planner keeps no sample of one.

Two more columns are computed from what a source said and are treated as
its text is. A verdict's `columns` say, among other things, how many
identifiers two beads share, and a name link's ranges say where a name
stands. Both are deleted with either bead, and `columns` is kept out of the
planner's statistics.

What a model answered to a caller's question (`match_reads`) was read in
the text too, and it is deleted when its statement is erased. It is yes, no
or unsure, or where in the text the words of an answer stand: the words are
not copied, and are read from the statement each time. The columns of that
place are kept out of the planner's statistics. The question is a caller's text, and may repeat a
source's. So the row holds a hash of it, made with the workspace's secret
key: the same question is found again, and nobody who reads the table can
try a guess against it or see that two workspaces were asked the same.

Rows are immutable. Triggers refuse updates and deletes on `events`,
`chunks`, `chunk_text`, `beads`, `pins`, `erasures`, `outbound_calls`,
`outbound_results`, `call_resolutions`, `chunk_reads`, `chunk_read_spans`,
`tool_outcomes`, `judge_reads`, `verdicts`, `arrows`, `edges`,
`name_links`, `match_reads` and `nominations`, and refuse `TRUNCATE` on
every table above. The one exception is an erase, and the triggers allow
exactly what an erase does: an event or a bead goes from live to erased and
keeps its engine-side columns; text, reads, spans and tool outcomes are
deleted only for an event that was just erased; and a verdict, a name link
or an answer to a question is deleted only when one of its beads is erased.
A scope keeps its name and workspace. The triggers stop mistakes, including
the table owner's. They are not a defence against the owner, who can drop
them.

The same tables refuse a new row about what was erased, whoever writes it:
a read or a tool outcome only for an event that is live, and a verdict, an
edge, a held arrow, a name link or an answer to a question only for beads
that are live and of the row's own workspace. An erase would not reach such
a row again. A name link's ranges lie inside the text of their chunks. A
nomination is taken only for two live beads of source content of its
workspace, and a receipt says it read a pair only for a nomination and its
two beads.

The graph keeps its shape in the table too. An edge joins two beads of its
own workspace and points at a bead of source content, and its arrow is one
of the directory's, of that arrow's type. Only a group bead `consists` of
members; every other arrow joins two beads of source content. A bead is
replaced or withdrawn at most once, a statement ends at most two beads and
with one arrow, and only a current statement ends a current bead, so a
chain grows at its head and no circle can close. Two writers that end beads
at once are put one after the other: each locks the two beads of its edge,
in one order, before it looks, so the second sees what the first wrote.

`work` is the one table the engine changes in place. It is a queue, not a
record: a row says what is still owed and is deleted when it is done.
`pending_chains` is the same kind of thing: a row is an arrow that waits,
and it is deleted when its check settles it.

## Identity

`event_key = (scope, source_ns, external_id, revision)`.

`event_id` and `chunk_id` are UUIDs derived from the event key with
HMAC-SHA-256 under the workspace's ID key. IDs are deterministic, so a
replay finds the same row. They are keyed, so an ID that survives an erase
does not let anyone confirm a guessed key.

The identity check compares the event-level hash before chunking:

| Stored | Offered | Outcome |
|---|---|---|
| Nothing | Any | Admitted. |
| Live, same hash | | `replay`. Nothing is written. |
| Live, different hash | Profile not editable, or a revision was given | `identity_conflict`. |
| Live, different hash | Editable profile, no revision | Admitted as a new revision, named from the content. |
| Erased | Any | `refused: tombstoned`. The surviving `event_id` is the tombstone, so no hash of the erased message is kept. |

An editable record's later versions are stored as revisions of its first
version, and only while that first version is live. Two first versions that
arrive together are both stored: one as the record, the other as a revision
of it.

A revision the engine names is named from the event's hash, so that the
same edit offered again is a replay. The ID of such a revision is therefore
a keyed hash of the record's key and content. It confirms nothing to anyone
without the workspace's ID key.

The engine refuses input that could be read two ways, as `malformed`: a
duplicate key at any depth, an unknown field inside a known one, and an
integer in an unknown field or in JSON content that canonical JSON would
round. It also refuses JSON nested more than 64 levels deep, counted from
the event. Parsers stop at some depth, and what is accepted must read back
from inside the records that later carry it.

A refusal lists at most 32 problems, the last of which counts the rest, and
each is cut to a bounded length. An answer does not grow with what it
refuses.

## Admission is one transaction

`Engine::admit` validates and chunks first, with no transaction open. Then
the store commits everything at once, starting with
`core_memory.begin_write`:

1. Hold the schema: wait for a migration that is running, and keep the
   next one from starting until this transaction ends.
2. Check that the store is at the engine's schema version.
3. Lock the workspace's change counter. The transaction is now the
   workspace's only writer until it ends.
4. Read the scope's state under that lock and require `active`. Pausing,
   revoking and erasing take the same lock, so none of them interleaves
   with a write.
5. Take the event's and its beads' numbers from the counter.
6. If the event is an edit of an editable record, require that record to
   be live.
7. Insert the event. If the ID already exists, write nothing and report
   what is stored.
8. Insert its chunks, their text and facets, and its beads.
9. Advance the reader's checkpoint, if one was offered.

One lock, taken first by every writer, is what keeps writers of a workspace
from deadlocking with each other, in whatever order a host combines
governance calls in one transaction. A transaction that governs several
workspaces should take them in a consistent order.

Callers authenticate to the engine with bearer tokens that carry scope
grants. The scope's own state is read from the database inside the
transaction, so revocation takes effect at once.

Content that contains U+0000 is refused, because PostgreSQL text cannot hold
it and the engine never alters content.

An event's content is bounded by its profile's `max_event_bytes`, and its
metadata (everything else it declares, as JSON) by
`limits.max_metadata_bytes`. Over either, the event is refused as
`oversize`.

## Ordering

Each event and bead has `time_at` and `time_basis`:

| Basis | When | `time_at` |
|---|---|---|
| `source` | The source gave an instant, to the second or better. | That instant. |
| `source_bucket` | The source gave a coarser time, such as a day. | The start of that period, in the offset the source gave. Events of one period are then ordered by admission. |
| `captured` | The source gave no usable time. | When the engine admitted the event. |

Events and beads are ordered in time by `(time_at, seq)`.

## Change order

Each workspace has a change counter. Every row the engine writes for the
workspace in `events`, `beads`, `erasures`, `outbound_calls`,
`chunk_reads`, `tool_outcomes`, `judge_reads`, `verdicts`, `edges` and
`name_links` carries `seq`, the next number from that counter. Taking a
number locks the counter until the transaction ends, so:

- within a workspace, rows commit in `seq` order;
- a reader that pages a table by `workspace_id = W AND seq > last seen`
  never misses a row, with no extra rule to follow;
- writers of one workspace commit one at a time: admissions, changes of
  scope state and erasures alike. Writers of different workspaces do not
  wait for each other.

A transaction that takes numbers and then writes nothing (a duplicate
admission, a checkpoint conflict) rolls back and returns them.

Numbers come from one counter per workspace, so a `seq` identifies one row
across those tables. An erasure changes existing rows in place and adds
one row to `erasures`; a reader that keeps derived data follows `erasures`
to learn what to remove.

Sequences owned by PostgreSQL would not give this guarantee: they hand out
numbers before commit, so a higher number can become visible before a lower
one.

## Checkpoints

A reader may attach a checkpoint to an event: a key, the sequence it expects
the store to hold, the next sequence, and a hash of its own position.

| Stored sequence | Result |
|---|---|
| Equals `expected_sequence` | Advanced to `next_sequence`. |
| Equals `next_sequence`, same hash | Already advanced. The same receipt is returned, so a retry after a crash is safe. |
| Anything else | `checkpoint_conflict`, with what is stored. Nothing is written. |

A checkpoint advances only with an `accepted` or `replay` outcome. A reader
that restarts asks the engine for its checkpoint and resumes from there.

### Reading a harness's transcript

`core-memory-source-claude-code` reads the file Claude Code keeps of a
session, and `core-memory capture claude-code` admits what it reads. It is a
source like any other: it builds SourceEvents and offers them to the
engine, and has no way into the store of its own.

- **One record, one event.** An event is a function of its own record and
  of nothing else: not the file's name, the line's place in it, or the
  records around it. Its `external_id` is the record's own ID. The same
  record read from a copy of the file, or read again after a crash, is a
  replay.
- **What was said, not what was done.** The person's prompts and the
  assistant's words become events. What a tool returned is most of a
  transcript and holds whatever was on the machine: file contents, command
  output, at times a credential. None of it is copied into the store. The
  model's thinking, a subagent's records and a compaction's summary are
  left out as well: the first two are not what was said to the person, and
  the third restates what is already stored.
- **Strict about a format that is not a contract.** A record with a known
  field of another type is unreadable, and one marked as the person's or
  the assistant's in an unknown shape is counted as such. Neither is
  guessed at. One row is given the benefit of the doubt: a prompt that
  does not say who entered it is taken as typed, because earlier builds
  say nothing, and leaving out what the person typed is the worse mistake.
- **A position names a record, not its text.** The checkpoint's sequence
  is the byte where the last stored statement's line ends, and its hash
  covers that byte and that record's ID. A reading that starts there finds
  the line that ends at the byte and checks it is that record. Nothing in
  the hash is derived from what was said, so erasing a statement leaves
  nothing of it in `checkpoints`.
- **The position moves only with a stored statement.** Lines left out
  after the last statement are read again next time, which costs little
  and needs no write of its own.
- **A file that does not hold its stored position is not read.** It is
  another file under the same name, or was written over. Reading it from
  its start would be safe, since each statement is known by its record,
  but reading on from the position would store part of a session as the
  whole, and the two cannot be told apart from inside.

## Erasing

`core_memory.erase_event(event_id, reason, actor)` erases one whole
message. In one transaction it deletes the event's text and facets, the
vectors made from that text, what a model read in it or answered of it, and
the work still queued for it, clears the event's key fields, hashes and
metadata, marks its beads erased, and writes the journal. It also deletes
what a judge computed from the message's content: see [what an erase does
to relationships](#what-an-erase-does-to-relationships). IDs, ranges and
links stay as the tombstone. Offering the event again is refused, and so is
any later row about it: the tables that hold what a model read or a judge
said take rows only for an event, or for beads, that are live.

`core_memory.erase_events(event_ids, reason, actor)` erases a list of
messages in one call and returns one row for each distinct ID: `erased`,
`already_erased` or `unknown`. It takes each workspace once, however many of
its events it erases, so it is the way to erase more than a handful.
Thousands of `erase_event` calls in one transaction hold the workspace for
as long as they take, and each is slower than the one before.

`core_memory.erase_key(scope, source_ns, external_id, reason, actor)` erases
every live revision of one source object.

`core_memory.erase_scope(scope, reason, actor, max_events)` erases live
events of a scope, oldest first: all of them, or at most `max_events`. It
holds the workspace while it runs, so no event is admitted to the scope
halfway through. To erase a large scope without holding its workspace for
long, stop capture first by pausing or revoking the scope, then call it in
batches until it returns 0. `core-memory erase scope` does this.

Erasing is a function, not an HTTP call, so a host can make it part of its
own governed deletion. The engine decides nothing about who may erase.

PostgreSQL keeps what was erased in places the erase cannot reach:

- **Table pages.** `VACUUM` marks an erased row's space free but does not
  overwrite it, so the bytes stay in the table's pages, its TOAST table's
  included, until new rows reuse the space or the table is rewritten. On
  PostgreSQL 18, a deleted row's text was still in its table's file after
  `VACUUM`, and gone after `VACUUM FULL`. `VACUUM FULL` locks the table
  while it runs; a tool such as `pg_repack` rewrites it without that lock.
- **Index pages.** `events_key_idx` can keep an erased key as a page
  boundary after `VACUUM`. `REINDEX INDEX core_memory.events_key_idx`
  removes it. `chunk_text_search_idx` can keep words of erased text as keys
  of its own pages after `VACUUM` has removed the rows they pointed to.
  `REINDEX INDEX core_memory.chunk_text_search_idx` removes them.
- **WAL and backups**, until they expire.

Operators who must remove erased text from disk should rewrite the tables
that held it, `chunk_text` above all, and reindex the indexes above, after
erasing. They should treat their backup retention as the longest erased
text can survive.

The planner's statistics are not on this list. `ANALYZE` copies sample
values of a column into `pg_statistic`, so the columns that hold what a
source said, or a hash of it, are excluded from statistics. That includes
`time_at` on events and beads, which is the source's own time until the
event is erased, and a checkpoint's hash. `ANALYZE` samples an index's
expressions too, and of a text search vector it keeps the most common
words, so the expression of `chunk_text_search_idx` is excluded as well.

The planner therefore has no histogram for `time_at`. A query for one
workspace's beads in a range of time uses `beads_window_idx` without one,
and so does `ORDER BY time_at, seq` with a limit. A host that filters on
`time_at` across workspaces should expect a default estimate.

## Roles and row security

| Role | May |
|---|---|
| `core_memory_engine` | Read and write the data tables. It reads model consent and cannot give it. What it stored it cannot change or delete, with two exceptions: its queue (`work`), and an arrow that waits for its check (`pending_chains`), which it deletes once the check is stored. The engine's login role is a member. |
| `core_memory_governor` | Execute the governance functions, which include giving and withdrawing model consent and saying what became of a call. Holds no table privileges. |

Both are created by the first migration if they do not exist. Every table
has row security enabled, with a policy for `core_memory_engine` only. A
host that reads beads or text adds policies for its own roles. The one
other policy is on the history of migrations, which holds versions and
checksums and no data: any role granted to read it reads all of it, as it
must to learn the store's version.

A judge reads across the scopes of a workspace, so a verdict or a name link
can be about beads of two scopes, and both were computed from what those
beads say. Each such row therefore carries the scope of each of its beads
(`earlier_scope` and `later_scope`; `a_scope` and `b_scope`), read from the
beads when it is stored. A host's policy can decide from the row alone who
may read it: a role that reads one scope reads what was judged inside it.
Edges and the beads a judge made hold IDs and one of a fixed set of words,
and carry no scope.

### Reading in place

A host that shares the database reads the engine's rows where they are and
keeps no copy. A correction or an erasure reaches it as the engine commits
it, with nothing to deliver or reconcile, which is why the engine has no
delivery step. Migrations 3, 5 and 6 add four views so that a reader does
not repeat rules the engine owns:

- `bead_state`: every live bead, whether it is current, the bead and arrow
  that ended it, whether it is in dispute, and the type its chunk was last
  read as. These are a judge's arrows as recall reads them: a bead is
  current while no `repl` or `withdraws` edge points at it, whatever has
  become of the bead that ended it, and a current bead is disputed while a
  `!contradicts` edge joins it to another live, current bead. What a source
  revised is not in it: the view is as migration 3 made it, and reads the
  tables it read, so a host's grants for it still hold.
- `revised_beads`: every live bead whose event its source replaced, the
  event that replaced it, and the bead that stands in its place. Joined to
  `bead_state`, it gives recall's whole rule; see
  [What a source revised](#what-a-source-revised).
- `bead_text`: the stored text of every live bead of source content, chunk
  by chunk; a tool call's bead has every chunk of its event.
- `links`: every edge, once for each of its two beads, with the bead at the
  other end and the relationship worded as it reads from this one. An edge
  is stored once and its arrow points the way its name reads, which is not
  the way time runs: "A replaces B" points from the later statement to the
  earlier. So a reader that starts from a bead would have to look at both
  ends of every edge and know each arrow's two names; the view does that
  once. A link is shown while both of its beads are live.

All are `security_invoker` views: they run with the rights of the role that
reads them, so that role's own grants and policies on `beads`, `edges`,
`chunk_reads`, `chunks`, `chunk_text` and `arrows` decide every row it
sees, and a view shows nothing its tables would not. Nothing is granted on
them. A policy that hides an edge hides what it says about currency and
disputes too, and a link whose other bead a reader may not read is not
shown from either end, so `links` never tells a reader that a bead it
cannot read exists. The views name the arrows that end and dispute, as the engine's
indexes do; a test checks them against the directory's flags, and the
migration that changes the directory replaces the views.

Migration 9 adds a fifth view of another kind, `call_outcomes`: not
memory, but what became of each model call (see
[A call that never said how it ended](#a-call-that-never-said-how-it-ended)).
It too runs with the reader's rights, over `outbound_calls`,
`outbound_results`, `call_resolutions`, `work` and `chunks`, and a role
without a policy on one of those sees the view as if that table were
empty. The engine's role is granted it, because the engine's own command
reads it. A host grants it to roles of its own.

The two roles belong to the database cluster, not to one database. A login
that holds one of them holds it in every Core Memory database of the
cluster it can connect to. Where one cluster holds databases that should
not share operators, revoke `CONNECT` on each from the logins of the
others.

Every function in the schema runs with `search_path` set to
`pg_catalog, pg_temp`, and every engine session sets the same. Nothing a
role creates in `public` or in a temporary schema is ever picked up in
place of a built-in function or type.

## Connecting

The database URL may carry a password, so it is read from an environment
variable by default and is never printed.

A connection to another machine always uses TLS, unless the URL says
`sslmode=disable`. The server's certificate and host name are checked
against the public web roots plus an optional private CA (`ca_file`). Only a
connection to the same machine may fall back to plain text when the server
offers no TLS.

Each connection sets a statement timeout, a 5-second lock timeout and a
15-second limit on idling inside a transaction, so a stalled engine cannot
hold a workspace's writers for long. It also sets its search path and
`READ COMMITTED` isolation, whatever the database's defaults are.

The driver's connect timeout covers reaching the server and not what the
server says next, so each attempt to connect runs on a thread of its own
and its caller waits no longer than three times the connect timeout for
each host named. An attempt that is given up on cannot be ended; it ends
when the server answers or the connection dies, and its connection is then
closed. At most eight such attempts are left running. Past that, connecting
fails at once until one of them ends.

A store call ends in one of these ways when it does not succeed:

- **Unavailable.** A timeout, a lost connection, a server that cannot be
  reached, or a database that takes no writes (a standby after a failover).
  The same request may work later. A caller is answered `busy`, and a retry
  of an event that did commit is a replay. A command exits with 75.
- **Access refused.** The server answered and would not open a session: it
  refused the login, has no such database, or failed the TLS check. Nothing
  will change until the configuration or the server does. A command exits
  with 1. A caller is still answered `busy`, because its request is not at
  fault and it should keep its event, while `/v1/ready` reports
  `store_refused` and the log says why.
- **Schema mismatch.** Treated the same way: `busy` to callers,
  `schema_mismatch` on `/v1/ready`, and 1 from a command.
- **Anything else** would repeat and is the engine's or the store's own
  failure. It is logged with its SQLSTATE and answered as an internal
  error.

## Upgrading

An engine writes only to the schema version it was built for.

1. `core-memory migrate`, run from the new build, applies the pending
   migrations. Each one first locks `schema_migrations`. Writes in flight
   finish; new writes wait.
2. When the migration commits, engines built for the old version are
   refused: every write transaction checks the version inside the database,
   and so does the read that starts every admission. They answer `busy`
   and report `schema_mismatch` on `/v1/ready`.
3. Replace the engines with the new build.

The lock on `schema_migrations` is the first lock everything takes. A call
that arrives during a migration then waits for it holding nothing the
migration needs, so the two cannot deadlock, and what the call reads
afterwards is what the migration left:

- a write starts with `begin_write`, which takes the lock and checks the
  version;
- every governance function takes it before it reads a table;
- a read of several statements, such as an export, takes it before its
  first query. Its snapshot is then taken after any migration it waited
  for, and no migration starts while it runs. A snapshot taken before a
  migration would show a table the migration rewrote as empty;
- a read of one statement has `schema_migrations` first in its FROM
  clause. PostgreSQL locks the tables of a FROM clause in the order they
  are written there; a table named only in the select list is locked after
  them. If such a read fails in a way that would repeat, the store reads
  the version by itself before it reports the failure, so a statement that
  a migration left unable to run is answered as `schema_mismatch` too.

A host transaction that has already read `core_memory` tables and then
calls a governance function can still deadlock with a migration.
PostgreSQL ends one of the two. A migration that was ended this way
changed nothing and can be run again.

A host transaction that changes more than one workspace should take them
in workspace ID order, which is the order `erase_events` takes its own.
Two transactions that take the same two workspaces in opposite orders can
deadlock, and PostgreSQL ends one of them.

Migrate as the role that is to own the schema. A `core_memory` schema that
another role created is refused, because its owner could attach code that
would run as the migrating role.

A migration never changes once released. The runner records a checksum of
each one it applies and refuses a database whose history differs.

2.0.0 released migrations 1 and 2, 2.1.0 migration 3, 2.2.0 migration 4 and
2.3.0 migration 5, and they no longer change. 2.4.0 and 2.5.0 added none,
and 2.6.0 released migrations 6 and 7. 2.6.1, 2.6.2 and 2.7.0 added none,
2.8.0 released migration 8 and 2.9.0 migration 9. 2.10.0 added none. A
database created by a build from before 2.0.0 must be recreated, not
migrated.

Migration 11 lets `match_reads` hold where in a statement the words stand
that answer a question: two columns, and two rules that say when they are
there. It checks the rows of that table once. No other table is touched,
and nothing a host reads is changed.

Migration 10 adds `match_reads` and lets the receipts hold a call that
answers a question (see [A question of statements](#a-question-of-statements)).
It adds one function and one trigger on `beads`, by which an erase takes the
answers with it, and re-checks one constraint on `outbound_calls`, which
reads that table once. No table, view, column or function a host already
reads is changed: `purpose` in `outbound_calls` and `call_outcomes` may be
`match`, for an engine with a `[matcher]` and no other.

Migration 9 adds `call_resolutions`, the view `call_outcomes` and the
governance function `resolve_call` (see
[A call that never said how it ended](#a-call-that-never-said-how-it-ended)).
It adds two columns to `outbound_calls`, `held_until` and
`request_id_header`, both null on every receipt written before, with one
check, which reads that table once, and one function that keeps the new
table's rules. It rewrites no table. No view, function or other column a
host already reads is changed.

Migration 8 adds `nominations` and lets the queue and the receipts hold
the read of a pair an operator names (see
[A pair an operator names](#a-pair-an-operator-names)). It adds two
functions that keep the table's rules, one trigger and one index on
`outbound_calls`, and re-checks one constraint on `outbound_calls` and one
on `work`, which reads each of those tables once. No table, view, column
or function a host already reads is changed.

Migration 7 lets a contradiction wait for its check. It changes the
primary key and two checks of `pending_chains`, which now holds a row for
each kind of arrow a statement waits with, and the check that ties a
verdict's note to its arrow, and it adds one index. No table, view, column
or function is added or changed. Migration 6 is described under
[What a source revised](#what-a-source-revised).

Migration 4 adds `chunk_vectors` and lets the queue and the receipts hold
embedding work (see [Finding the meaning](#finding-the-meaning)). It needs
no extension: vectors are stored as `real[]`, so it applies to every
database, and it changes nothing for an engine with no `[embedder]`. It
re-checks two constraints on `outbound_calls` and one on `work`, which
reads each of those tables once.

Migration 3 adds two views for a host that reads the engine's tables in
place, `bead_state` and `bead_text`; [Reading in place](#reading-in-place)
says what they hold. It changes no table.

Migration 5 adds a third, `links`. It changes no table either, and reads
nothing a database at version 4 lacks.

Migration 2 builds the [recall](#recall) index over the text of every
chunk stored. Admissions wait while it is built, as they wait for any
migration, so on a large store run it when a pause in writing is
acceptable.

## Model calls

A model reads each chunk once a reader is configured: a `[reader]` section
that names a `[[binding]]`. A model reads each tool call once a tool reader
is: a `[tool_reader]` section. A model judges how beads relate once a judge
is: a `[judge]` section, described under [Relationships](#relationships).
A model gives each chunk a vector once an embedder is: an `[embedder]`
section, described under [Finding the meaning](#finding-the-meaning).
A model answers a caller's question of statements once a matcher is: a
`[matcher]` section, described under
[A question of statements](#a-question-of-statements).
Without any of them the engine calls no model, and everything else works
the same.

### What a read is

The model is shown a batch of chunks, all of one scope and one source
profile, under handles (`C1`, `C2`, ...), and the request names the
handles it must answer, one item each, in order. The types it may choose
from follow its instructions, so every batch of one vocabulary starts with
the same text (prompt revision 6). For each chunk it answers with:

- **a type**: one key of the vocabulary, or an abstention (`no_fit`,
  `insufficient_evidence`, `ambiguous`). An abstention is a completed
  judgment. It is stored and is not retried. The chunk is kept, judged and
  found as any other; only its type is missing. Which messages have a type,
  small talk among them, is the vocabulary's to say: the prompt has no rule
  of its own about them;
- **entities, actions and outcomes**, each as a quote of the chunk. An
  entity has one of memoriesQL's entity kinds (person, organization, group,
  place, project, product, system, agent, artifact, event), or `other` for
  a named thing that is none of them.

A quote is looked up in the chunk and kept as the byte range where it was
found. Nothing the model wrote is stored: a type is a key of the
vocabulary, and a span is a range of text the source wrote. A quote that is
not in the chunk is not a finding. A quote that is nowhere in the chunk
exactly is looked for again loosely (validator revision 3):

- runs of whitespace are read as one space;
- curly quotation marks and apostrophes, dashes and an ellipsis are read as
  `"`, `'`, `-` and `...`;
- invisible characters are left out.

Models write a straight apostrophe for a curly one, and a space for a line
break. Either way the range kept is of what the source wrote. A loose
match takes in each typographic character whole, so a dot never matches
inside an ellipsis, and occurrences are numbered without overlap.

A reply that breaks the shape is rejected whole and repaired once: the
model gets its reply back with what was wrong. On that second attempt a
quote that is still not found is dropped and counted (`spans_rejected`)
rather than failing the batch. A source profile's `types` narrows which
types its chunks may be given.

The problems quote the reply, so they go back to the model and nowhere
else. The round's log line lists what kinds of thing its rejected replies
had wrong (`reply_faults`), a first reply that the repair put right
included: `not_json`, `shape`, `unknown_chunk`, `unknown_type`,
`unknown_abstention`, `unknown_entity_kind`, `answered_twice`,
`missing_chunk`, `quote_not_found` and `quote_limit` (a quote too long, or
too many of one kind). It also counts the quotes the stored reads left out
(`quotes_dropped`). Together they say what a repair cost was spent on.

Every read records its reader: the binding's ID and model, the prompt
revision, and `binding_rev`, a hash of everything that affects what the
model says (provider, endpoint, model, sampling settings, output limit, the
prompt, the reply shape and the validator), plus the vocabulary's hash.
Timeouts, budgets and credentials are not part of it. The order of the
reply shape's fields is, where the provider
[follows it](#the-order-of-a-reply). Reads are added,
never changed: the read with the highest `seq` for a chunk is the current
one.

### Tool calls

A tool call is an event whose content is `{"tool_call": {"tool", "input",
"output", "is_error"}}`, admitted under a profile for tool calls such as
the built-in `core.tool_call`. Its text is kept whole like any other: the
arguments in canonical JSON, a line feed, and the output byte for byte. The
event records the tool's name and where the arguments end.

Among beads a tool call is one, with the event's own ID, however many
chunks its text was cut into. Its chunks are not read one by one. The call
is read whole, once, in a model call of its own.

Code shortens the text first, and the model is shown everything that is
left, with no limit on its length. The compressor (`tool.lines`, revision
1) applies three fixed rules, to the arguments and to the output:

1. three or more consecutive lines that are the same, or the same but for
   their numbers, become the first of them and a count. A number that is
   zero is only like another zero, and a line that reports trouble only
   like another that does, so `0 failed` never stands for `12 failed`;
2. of what remains, the first 40 and the last 40 lines are kept, each with
   its count, and between them only lines that report trouble (`error`,
   `fail`, `panic`, `exception`, `traceback`, `warning`, `fatal`, or an
   exit status other than zero anywhere in the line);
3. a line longer than 1,000 bytes keeps its first 600 and its last 200.

Nothing is rewritten. Every line shown is a line of the call, a shortened
line of the call, or a marker in square brackets that says how much was
left out. A marker is written only where it takes less room than what it
stands for, so what is sent is never longer than what is stored. The text
is read once, front to back, and what is held is what will be shown.
Changing a rule means a new compressor revision.

The model answers with three things, and these are what is stored:

- **action**: what the call did, in at most 120 characters;
- **outcome**: what came of it, in at most 200 characters;
- **status**: `succeeded`, `failed`, `partial` or `unknown`. `unknown` is a
  completed judgment, not a failure to answer.

Each is one line of plain text: it shows at least one character, and holds
none that would end the line or turn the direction of the text around it.
A reply of another shape is rejected and repaired once, as a read of chunks
is. This is the one place the engine
stores text a model wrote: a later reader is given this record in place of
the tool's own text, which stays in the store and is not sent again.

A tool outcome records its reader as a read does, and the compressor's ID
and revision with it. The reader's `binding_rev` covers the compressor too,
so a tool reader and a chunk reader on one binding are different readers.
Outcomes are added, never changed: the one with the highest `seq` for a
call is the current one.

The call's receipt names every chunk of the event, and its byte count is
of the text as it was sent, after shortening. The budget counts the same.
If the stored text does not hold what its event says it holds, no call is
permitted, no receipt is written, and the work is set aside.

### The four steps of a call

1. **Permit.** One transaction, starting with `begin_write`, checks that
   the scope is active and has granted the binding's destination, checks
   the budget, reads the text, and writes the call's receipt in
   `outbound_calls`. A refusal sends nothing and writes no receipt. The
   receipt is committed before any text leaves the engine.
2. **Call** the model through `ModelTransport`: one request, with no hidden
   retry or fallback. The adapters send over HTTPS, through the proxy that
   `HTTPS_PROXY` names unless `NO_PROXY` lists the host, and check the
   server against the public web roots plus an optional private CA
   (`[models] ca_file`). An adapter signed in to rather than given a key
   may first renew its access token, which sends OpenAI's sign-in service
   no source text (see [Paying with a ChatGPT plan](#paying-with-a-chatgpt-plan)).

   A binding may name a request header (`request_id_header`). Each call
   made through it then carries its receipt's ID as that header's value:
   beside the request, never in the prompt, and nothing else is added. It
   is what lets a record kept outside the engine be matched to one permit
   afterwards (see
   [A call that never said how it ended](#a-call-that-never-said-how-it-ended)).
   No header is sent unless a binding names one. The setting is no part of
   a binding's revision: it changes nothing a model is asked.

   A request's instructions are the same for every call of a reader, a
   tool reader or a judge, and come first. The Anthropic adapter marks
   them for the provider's prompt cache. What a call reads from the cache
   costs a tenth of the input price or less (a twentieth on Claude Opus
   5.5), and what it writes there a quarter more than that price; an entry
   lasts five minutes past its last use. A judge's instructions are most of
   what it sends. Instructions too short to cache
   are sent the same way and are not cached. OpenAI caches a long prompt's
   start by itself. Either way the round's log line counts the input tokens
   read from and written to the cache (`cache_read_tokens`,
   `cache_write_tokens`), which are part of `input_tokens`. Caching changes
   nothing a model says, and is not part of a binding's revision.

   A provider may leave such a count out, and a reply that does has not
   said zero. `Usage` carries each as a count or as nothing, and an adapter
   gives nothing unless the reply holds a count: OpenAI's API has none of
   what a call wrote, so that one is never known there. A round's line
   gives a count only if every reply it counted gave one, and `null`
   otherwise, as it does for a round with no reply at all. A sum of what
   some replies gave is not printed: it would stand beside `input_tokens`,
   which counts every reply, and read as a smaller share of them than was
   cached. `0` is therefore always a count a provider gave. The totals of a
   run follow the same rule over all its replies. An embedding has no such
   count: its round adds to the totals' tokens and leaves their cache
   counts as they are. None of this is stored: a call's receipt
   (`outbound_calls`) holds the tokens reserved for it, its result
   (`outbound_results`) the input and output tokens the provider
   reported, and the cache counts are printed and kept nowhere. [The guide](guide.md#what-a-round-prints) says which field of
   each provider's reply a count is read from.

   A judge's read says as well where its list of memories can be cut so
   that the start of it is kept: after every fourth bead of the window, as
   far as the first new bead. The Anthropic adapter sends the list in
   those pieces, the same text as before, and marks the last cut. While
   [the window keeps its start](#a-judge-read), the next read usually
   opens with the same pieces and reads them from the cache. Not always:
   how a bead is written depends on what else is shown and on what has been
   recorded since. A thread is named once two of its beads are shown, and a
   bead may have been ended or joined to a group. The cache then serves no
   further than the change. Everything after the last cut is sent at the
   full price: the few beads that did not make up another four, the first
   new bead and all that follows it, which for a statement that arrives
   late can be most of the window. A read with fewer than four beads before
   its first new one is not cut at all. A read with no other within five
   minutes pays the quarter more for what it marked and gets nothing for it.
   Other adapters send the list whole.
3. **Validate** the reply against the closed shape above. The engine checks
   every reply itself. It asks the provider to hold the judge's and the
   tool reader's replies to their shape, and not the chunk reader's: held
   to it, Claude Haiku 5.5 typed every chunk, small talk included, and
   quoted nothing (`eval/reader-probe`). A shape is sent with its fields
   in [the order they are asked for](#the-order-of-a-reply).
4. **Finish.** One transaction records how the call ended in
   `outbound_results`, stores the reads and their spans, or the tool
   outcome, and settles the queue. A read is stored only for a chunk the
   receipt names whose text still exists and whose scope is still active,
   and a tool outcome only for the event the receipt's chunks belong to,
   on the same terms. The tables themselves take a read or an outcome only
   for an event that is live, whoever writes it.

   The end of a call is recorded once. A store that is busy when a reply
   arrives, because another transaction holds the workspace or the
   connection dropped, is asked again before the reply is given up, and
   asking again stores nothing twice. A provider's own count of the tokens
   it used is a number from outside: one too large to store is recorded as
   the largest that can be.

#### The order of a reply

A model writes a reply from the start and cannot go back, so the order of
the fields is the order in which it settles things. The instructions of a
judge ask for the memory a new one is related to and then for the arrow
between them. Written the other way round, the arrow comes before what it
points to. The instructions end with an example of the reply, and every
shape requires its fields (`required`) in the order the example shows.

Where a provider holds a reply to the order of the schema's `properties`,
that is the order they are sent in: those a shape requires first, as it
requires them, then any others by name. Anthropic's API does so, and a
server of open models (`openai-compatible`) may build the grammar of a
reply that way. OpenAI's own API and a ChatGPT plan are given the shape
without `strict`; their fields are sent by name, and the replies seen from
them followed the example. The adapter of a provider says which of the two
it is, and whatever builds a binding marks it so (`follows_schema_order`),
as the command does. A config cannot, and an adapter sends the fields of a
binding that is not marked by name.

It changes what a model says, so it is part of the binding's revision, only
for a marked binding and only where a shape's order is not the order by
name. Two shapes are not: a judge's reply, and a matcher's yes or no. The
engine up to 2.10.0 sent fields by name to every provider, so on a marked
binding those two have a revision of their own since. What was recorded
under the earlier one stays as it is. A pair it judged is judged again only
when somebody asks for it, with `read queue --reread`, and a question it
answered with yes or no is put to the model once more when it is next
asked. A check's shape, a tool reader's and the one of `sem_extract` are in
the order of their names either way.

A call with a receipt and no result was permitted and never accounted for:
its text may have been sent. A revocation or a pause that commits before a
permit is always seen by it, because both take the workspace's write lock.
One that commits during a call lets the call finish and stores nothing
from it.

A **destination** is the host of a binding's endpoint, in lower case, with
its port if it names one. It is derived from the endpoint and never written
by hand, so a binding pointed somewhere else needs consent again. A binding
whose calls are made as one person's signed-in account, paid by their own
plan, is a destination of its own: `signed-in@` and the host. Whatever
builds the binding marks it so from its provider (the command does it for
`openai-chatgpt`); a config cannot, and that provider's transport refuses a
binding that is not marked. A plan's terms can limit whose activity it may
serve, so a scope allowed to send text to a host with a key is not thereby
allowed to send it on someone's plan.
`core_memory.grant_destination(scope, destination)` and
`revoke_destination` are governance functions; `core-memory scope allow`
and `scope disallow` call them. The engine's role cannot.

A binding may carry a budget of calls and tokens per workspace per UTC day.
It is counted from the receipts, in tokens reserved: the most a call may
use, whether or not it does.

### The queue

Admission adds one `work` row for each chunk it stores while a reader is
configured, and one for each tool call while a tool reader is.
`core-memory read queue <scope>` adds what was stored before that, and
with `--reread`, what was only read by another binding revision than the
configured one or, for chunks, with another vocabulary.

A reader claims a batch of chunks, or one tool call, with `FOR UPDATE SKIP
LOCKED`, so readers never wait for each other, and holds it under a lease.
A reader that dies leaves its work to be claimed again when the lease runs
out.

Each kind of work (chunks, tool calls, beads to judge) is done in a lane of
its own: a thread with its own store connection and transport, so a slow
call of one kind holds no other back. Chunks get `reader.workers` lanes (1
by default, at most 16), each reading a batch at a time, so a backlog is
read that many times as fast, as far as the provider's rate limits allow.
Lanes share nothing but the store. Two lanes never get one item, and a
day's budget is checked under the workspace's lock, so lanes together
spend no more than one would. Changing the number of workers changes no
read's identity.

| What happened | What becomes of the work | `problem` |
|---|---|---|
| The reply was valid | Deleted. The reads are stored. | |
| The scope has not granted the destination | Put off, and due again when it is granted. | `no_consent` |
| The scope is paused or revoked | Put off, and due again when it is active. | `scope_not_active` |
| The day's budget is spent | Put off until the next UTC day. | `over_budget` |
| The provider did not process the request | Tried again after `retry_backoff_ms`, or the provider's own delay. | `provider_unavailable` |
| The request may have been processed | Tried again after `retry_backoff_ms`. | `call_in_doubt` |
| The model declined | Tried again alone, one chunk to a call. A chunk that was sent alone, and a tool call, is set aside at once: the same request would get the same answer. | `model_refused` |
| The request did not fit the model's context, or the reply was cut off at `max_output_tokens` | Tried again alone, as above. | `did_not_fit` |
| The reply was invalid twice | Tried again alone. | `reply_invalid` |
| A chunk of the batch was erased before the repair | Nothing more is sent. The rest is tried again after `retry_backoff_ms`. | `batch_changed` |
| The provider turned the request itself down | Tried again after ten minutes. An operator has to fix the binding. No lane of that kind (chunks, tool calls or judging) starts another call for those ten minutes: a wrong key or model fails every call alike. Lanes that were already calling may each be turned down too. | `binding_rejected` |
| The server's certificate is not trusted | Nothing was sent: the receipt says `not_sent`. Tried again after ten minutes, and no lane of that kind starts another call meanwhile, as for a binding turned down. An operator has to trust the certificate's authority with `[models] ca_file`, as behind a proxy or gateway that re-signs TLS. | `endpoint_untrusted` |
| A binding signed in to cannot use its sign-in: there is none, it has ended, it lacks the plan's permission, or its owner has not agreed on this machine to calls in the background | Nothing reached the model: the receipt says `not_sent`. Tried again after ten minutes, and no lane of that kind starts another call meanwhile. The owner has to sign in again (`core-memory login chatgpt`). | `signin_required` |
| The plan behind a binding has used what it may for now | Tried again after ten minutes, and no lane of that kind starts another call meanwhile. The receipt says `not_sent` if the provider turned the call away, and `in_doubt` if it stopped a reply it had begun. A call turned away costs the work no attempt, unless another call was made for it that round: the allowance comes back by itself, so the work waits for it instead of being set aside. | `plan_limit_reached` |
| A tool call's stored text does not hold what its event says | Set aside at once. Nothing is sent. | `text_unreadable` |
| The work was handed out `max_attempts` times and never settled | Set aside, when it would have been handed out again. | `attempts_spent` |

Work that was put off before any call was made does not count as an
attempt, and neither does a call a plan turned away at the door because its
allowance is spent for now. Once a call was made for it, the attempt counts
whatever comes next: a repair that is not permitted leaves the work put off and one attempt
poorer. After `max_attempts` calls an item's work is set aside as `failed`,
until `core-memory read retry` puts it back.

The count is also kept where work is handed out. A reader that dies with
its work, or cannot record how its call ended, leaves a lease that runs
out. That work is handed out again, and the call made again, but only
until its attempts are spent. Then it is set aside as `attempts_spent`. No
call is made more than `max_attempts` times for one item, whatever fails.
`core-memory read status` shows the counts, one line for each kind of
work: chunks, tool calls, beads to judge, arrows to check, pairs an
operator named and chunks to be given a vector. A pair's work is never
queued or set aside: its line counts the pairs being read now.

`core-memory serve` runs the lanes beside the server for as long as it
serves. `core-memory read run` runs them all at once and stops when no lane
has anything due. A lane that finds nothing waits while others work, since
reading a chunk can make its bead due to be judged.

### A call that never said how it ended

A receipt is committed before anything is sent, and how the call ended is
written after. A worker that dies between the two leaves a receipt and no
result. A transport can also say that it does not know (`in_doubt`): the
connection broke after the request went out, or a reply stopped part way.
Either way the text may have been sent. The engine does not send it again
because of that alone, and what the call reserved stays counted against
the day. What it cannot do by itself is find out what happened: only the
other end knows.

Migration 9 lets an operator who has found out say so, for one call, and
lets anyone read the answer back by the call's ID. It makes no model call.

**What identifies a call outside the engine.** A time, a bead's ID or the
size of a request does not: two calls can share all three. The one thing
that does is the call's own ID, and only if the call carried it. So a
receipt keeps the name of the header its ID was sent under
(`outbound_calls.request_id_header`), and it is null for a call that
carried none, which includes every receipt written before version 9. A
finding is taken only for a call that carried its ID. For any other, no
record can be known to be of it, and it stays unresolved for good.

| Transport | Can a record be matched to a call? |
|---|---|
| `openai`, `openai-compatible` | Yes, where the server or a gateway in front of it keeps a log of requests by a header the client sets. OpenAI documents that it logs `x-client-request-id` for its chat and embedding endpoints and that its support can find a request by it. It documents no way to look one up by program, so the evidence is its answer to a support request. A gateway or proxy of the operator's own that logs the header is evidence the operator holds directly. |
| `anthropic` | Only through a gateway or proxy that logs a header of the request. Anthropic's API gives a request an ID of its own in the reply, which a caller that died never saw, and takes none from the client. Called directly, nothing identifies the call. |
| `openai-chatgpt` | No. The header is refused for this provider: nothing documented keeps it, so nothing could be found by it. |

**What an operator says.** `core_memory.resolve_call` is a governance
function, and `core-memory call resolve` calls it. It takes the workspace
and the call's ID, the purpose, binding revision, destination and attempt
of the permit the evidence is about, and what was found:

- a **finding**, one of two. `not_processed`: the model did not process
  the request; it never arrived, or it was turned away before the model
  ran. `processed`: the model processed the request, and the engine kept
  no reply.
- the **kind of evidence**, one of two: `provider_record`, the record of
  whoever ran the model at the destination, or `gateway_record`, the
  record of a gateway or proxy the request went through. Both are found
  by the ID the call carried. There is no kind for a timeout, an expired
  lease or an operator's belief, because none of them shows what the
  other end did.
- a **reference** to where that record is kept: the record's own ID, a
  support ticket's, or a digest of a saved copy. One token of up to 128
  letters, digits, `.`, `_`, `:` and `-`, so that no sentence fits in it.
- the **actor** who says so.

It answers with one word:

| Answer | What it means |
|---|---|
| `resolved` | The finding is recorded. |
| `unchanged` | The same finding, kind and reference are recorded already. Nothing was written, and whoever recorded it first stays its actor. An operator whose first answer was lost asks again and gets this. |
| `conflicts` | Something else is recorded for the call. It stands. |
| `unknown_call` | The workspace has no call with that ID. |
| `not_this_call` | The receipt's purpose, binding revision, destination or attempt is not what was said. Evidence about a repair, a check or a call through another binding is not taken for this one. |
| `outcome_known` | The call has a result that says what happened. Nothing is owed for it, whether or not it carried an ID. |
| `no_request_id` | The call has not said how it ended, and it carried no ID. No record can be known to be of it, so no finding is taken, now or later. |
| `in_flight` | The call carried its ID, has no result yet, and the lease its work was held under has not run out: it is being made. |

The last three are asked in that order, so each means one thing. A call
that said how it ended is never answered as one nobody can account for.
`no_request_id` comes before `in_flight` because asking again later would
not get a finding taken. It says what can be recorded from outside, and
nothing of whether the call is over: a call with no result may still
record its own, while its lease runs or after it, and is then answered
`outcome_known`. `effective` says where an open call stands: `in_flight`
while its worker may yet be heard from within its lease, `unresolved`
once that has run out. A host that lets an owner set an open call aside
reads `effective` for that, never this answer.

The engine checks that the evidence is bound to the right permit and that
the call's outcome is open. It cannot check what a provider's record
says: that is the operator's statement, kept with who made it, when, of
which kind and where the record is. A record that does not hold the
request shows it did not arrive only as far as the record is complete.

**What is read back.** The view `core_memory.call_outcomes` has one row
for each call: its receipt, its `result` as the engine recorded it, the
finding, and the outcome that follows from the two (`effective`).
`core-memory call show` prints one call and `core-memory call open` the
open ones.

| `effective` | When |
|---|---|
| `accepted`, `rejected`, `refused`, `not_sent`, `failed` | The call's own result, where it says what happened. |
| `not_processed`, `processed` | What was found, for a call with no result or one in doubt. |
| `in_flight` | No result, and the lease has not run out. |
| `unresolved` | No result, or one in doubt, and nothing found. |
| `contradicted` | A result that arrived after the finding says otherwise. |

A call is open while it is `in_flight`, `unresolved` or `contradicted`.
The original is never overwritten: `result` and the token counts are what
the engine recorded, a count the provider never gave is null and not
zero, and a refused call whose usage is unknown is still `refused`, not
an unanswered call.

A call with a result that says what happened is closed, whatever the
result. A check that was declined is one: `refused`, its token counts
null, what it reserved still counted, and the check it was making set
aside (`work_failed`). `core-memory call open` does not list it, and a
finding for it is answered `outcome_known`. It is read by its ID with
`core-memory call show`, or from the view, which holds every call. What
is set aside is the queue's to put back, as before, and is no part of
what became of the call.

**A resolution is a statement about a call and changes nothing else.**
The call's reservation stays counted against the day's budget, whatever
was found: a request found not processed still spent its permit. No
verdict, edge or read is written from a finding, no read is marked
stored, no statement is ended, no held arrow is released, no work is
settled, queued or retried, no grant is changed, and no call is permitted
because of it. What the engine still owes for what the call was reading
it owes as before, and the view counts it beside the call: `work_held`
under a lease that is running, `work_lapsed` under one that ran out,
`work_ready` waiting, `work_failed` set aside. A named pair whose read
has been asked for again has no work left: its request has had its one
read, and the two beads' own judging is separate.

**A reply that arrives late is stored as ever.** A worker that was only
slow still records how its call ended, and a judgment it brings is stored
on the usual terms. `resolve_call` holds the workspace, as the write of a
result does, so a late result is written either before the function
reads, and the answer is `outcome_known`, or after it has committed.
After a finding the result is weighed against it. An `accepted` or
`rejected` reply from a request found not processed, or a request found
processed that was `not_sent` or `failed`, is `contradicted`: both rows
stay, the call counts as open, and nothing settles it, since a second
finding is `unchanged` or `conflicts`. `refused` goes with either
finding, because a model that declined processed the request and a
request that did not fit was not. A late `in_doubt` leaves what was
found.

A lease is set by the engine's clock and judged by the database's, when
the statement that reads the view began. If the engine's clock runs
behind, a call can look lapsed a little early. A lease is at least twice
the call's timeout and ten seconds, and a finish that comes after a
finding is still written and weighed as above.

`call_resolutions` holds a call's ID, two words from fixed sets, the
operator's reference and actor, and a time. It holds nothing of what was
sent and nothing a model or a provider wrote, so an erase does not reach
it and it reopens nothing an erase removed. Its rows are never changed or
deleted, and the table itself refuses a row for a call that carried no
ID, has a result that says what happened, or belongs to another
workspace, whoever writes it. The engine's role reads it and cannot write
it. The reference and the actor are kept out of the planner's statistics.

### What is never written down

The queue, the receipts, the results and the logs hold IDs, counts and
problem codes. They hold no source text and nothing a model or a provider
said: a provider's error message can quote the request. What an operator
found out about a call is two words from fixed sets and a reference of
one token. What a model wrote
about a tool call is in `tool_outcomes` and nowhere else. Of what a judge
wrote, nothing is kept as text at all: a verdict is one of a fixed set of
words, an arrow is a key of a fixed directory, and a name is a range of a
chunk. A question a caller asks of statements is in none of them, and what
a model answered is one of three words.

### Paying with a ChatGPT plan

A binding with `provider = "openai-chatgpt"` pays for its calls with its
owner's ChatGPT Plus or Pro plan instead of API credits, through OpenAI's Sign
in with ChatGPT for open-source apps. It is built from OpenAI's documentation
of that flow and bound by its terms (effective 2026-11-04). The adapter is
`core-memory-model-chatgpt`. Core knows nothing of it beyond two transport
errors any signed-in provider could give.

**Signing in.** `core-memory login chatgpt` asks the owner first whether Core
Memory may use the plan in the background, and stops, saving nothing, without
a `yes`. It then makes and saves this machine's host ID if it has none
(`urn:uuid:` and a random UUID, in `chatgpt-host-id` beside the credentials
file), listens on `127.0.0.1` (port 1455 if it is free), and opens the
system browser at OpenAI's authorize endpoint with a fresh `state`, `nonce` and
PKCE (`S256`) verifier, the scopes `openid profile email offline_access
resource.invoke chatgpt.tokens.use.direct`, and `resource =
https://api.openai.com/v1`. A first sign-in registers the app as "Core Memory"
(`client_id = dynamic_agent_client`, `agent_name_hint`); a later one reuses the
client issued then and hints the account by its email. It never sends the ID
token as a hint: the URL is printed and passed to the browser on a command line
other users of the machine can see.

The callback must carry the attempt's `state`; one that does not is turned
away and the wait goes on. A first sign-in must return an issued client, and a
later one may not name a different client. The code is exchanged with the
verifier and no secret. The ID token must be signed RS256 by a key in OpenAI's
published key set, issued by `https://auth.openai.com`, to the issued client,
unexpired, and carry the attempt's nonce. Its `sub` is the account, and a later
sign-in must be the same account. A sign-in without the plan scope is kept but
says so, and the transport makes no call with it; `login chatgpt --consent`
asks again (`prompt=consent`).

**The credentials file** holds the record OpenAI's guide lists (email, issuer,
subject, issued client, host ID, ID, access and refresh tokens, expiry, granted
scopes, `saved_at`) and one field of Core Memory's own: `background_use`, when
the owner agreed, on which host, to which revision of the question. It is the
binding's `credentials_file`, relative to the config file, or
`~/.config/core-memory/chatgpt.json`. It is written whole: to a new file made
owner-only (`0600`) beside it, then renamed over it, in a folder made `0700`. A
file other users can read is refused. It is not in the database: tokens are
not source text, and the terms keep their storage local and under the user's
control.

**A call** reads the file each time. It sends nothing unless the file holds
the plan scope and the owner's consent recorded for this machine's host ID.
When the access token has less than five minutes left, or the API turned it
down on the last call, the call renews it first: it takes an exclusive lock on
`<file>.lock`, reads the file again, uses the token another process renewed
meanwhile if there is one, and otherwise renews with the saved client and
refresh token and no scope, then saves the new tokens together. Refresh
tokens rotate, so two processes renewing one sign-in would spend the same
token twice; the lock prevents it. The call itself is one `POST
https://api.openai.com/v1/responses` with `store: false`, `stream: true`,
the system prompt as `instructions`, the request as one `input` item, the
reply's JSON Schema as `text.format` where the engine asks for it, and the
binding's `reasoning_effort`. None of the fields the plan's route refuses is
sent: not `max_output_tokens`, which the engine still reserves against a
budget, and not `temperature` or `seed`, which a binding may not set. The
endpoint is fixed: a binding that names another is refused before anything is
read, and nothing in the config or the environment changes where a token
goes. A call succeeded only if its stream reached `response.completed`.

| What came back | Transport error | `problem` |
|---|---|---|
| 401, from admission or `subscription_sharing_invalid_user`; no sign-in, no plan scope or no consent here; a refresh token OpenAI says is spent (`invalid_grant`, `invalid_refresh_token`, `token_expired`, `refresh_token_expired`, `refresh_token_invalidated`, `refresh_token_reused`), whose tokens are then cleared | `SignInRequired` | `signin_required` |
| 429 `subscription_sharing_usage_limit_exceeded` | `LimitReached`, not started | `plan_limit_reached` |
| `response.failed` with that code, after the reply began | `LimitReached`, started | `plan_limit_reached` |
| 403 (admission, `subscription_sharing_user_not_eligible`, `subscription_sharing_route_not_supported`, `chatpass_v2_*`), 400 `subscription_sharing_unsupported_capability` (its `param` named), refresh `invalid_client` | `Permanent` | `binding_rejected` |
| 503 (admission, `subscription_sharing_usage_unavailable`, `subscription_sharing_user_unavailable`), other 5xx, other 429, 408, a renewal that could not reach OpenAI | `Transient` | `provider_unavailable` |
| 400 `context_length_exceeded`, 413, `response.incomplete` for `max_output_tokens` | `DidNotFit` | `did_not_fit` |
| `response.incomplete` for `content_filter`, a refusal in the reply | `Refused` | `model_refused` |
| Any other `response.failed`, an `error` event, a stream that ended without `response.completed` | `InDoubt` | `call_in_doubt` |

A 401 is not tried again by the call that got it: the next call renews the
token first. An error names OpenAI's status, code, `param` and request ID, and
holds no token: one a server repeated is taken out.

**Signing out.** `core-memory logout chatgpt` ends the renewable session at the
revocation endpoint OpenAI's configuration names, which must be on OpenAI's
sign-in host, trying twice more after a network failure or a server error.
It then clears the
tokens and the consent, keeping the account, its issued client and the host ID
for the next sign-in, and says if OpenAI did not confirm the session ended.

**A server without a browser.** A loopback callback reaches the machine with
the browser, so the owner signs in there and copies the file to the server
over SSH. `login chatgpt --import FILE` on the server makes the server's own
host ID if it has none, puts it in the record in place of the other machine's,
asks for and records the owner's consent there, and refuses a different
account than one already signed in. The server renews the tokens from then on.

**The terms, as built.**

- *Tokens through the supported flow, stored locally under the user's
  control.* Only the flow above obtains them; they are kept in the owner-only
  file and nowhere else, never in a URL, a log, an error, a receipt or the
  work queue. A token's `Debug` form is a placeholder.
- *Requests from a runtime only that user controls, for their own activity.*
  The engine runs where its owner runs it. A scope's text goes to the binding
  only after `scope allow` grants `signed-in@api.openai.com`, and the
  question at sign-in, the guide and the example config tell the owner to
  grant it only to scopes that hold their own activity. The grant is the
  plan's own: a scope allowed for an `openai` API-key binding
  (`api.openai.com`) is not allowed for this, so switching a reader to the
  plan sends nothing until each scope is allowed for it.
- *Express consent before background use.* Asked before signing in, recorded
  with its time, host and revision; without it no call is made.
- *The connected application only.* The token serves this engine's own
  calls. No command prints it, nothing hands it to another program, and the
  engine offers no API through it.
- *No charge, no pooling, the app's own name.* Core Memory charges nothing,
  keeps one account per credentials file, and registers as "Core Memory".

Sign-in, renewal, the stream and every mapped error are tested against a
stand-in for OpenAI's servers with a test signing key. The flow has not yet
been run against OpenAI's own servers: `auth.openai.com` was not reachable
from where it was built.

## Relationships

A judge model reads each new bead against the beads near it in time, from
every scope of its workspace, and says how they relate. It runs once a
`[judge]` section names a `[[binding]]`. Code computes what the judge is
shown and records what it says. Code never proposes an edge and never picks
a pair: a bead is shown because of when it happened, or because a new
bead's source names its event, and for no other reason, and a score is
never evidence.

### The arrows

The relationships are those of Mark Burgess's Semantic Spacetime, as his
SSTorytime implements them. Every relationship is an *arrow*, and every
arrow belongs to one of four types of association:

| Type | Burgess | What it says |
|---|---|---|
| `near` | 0, proximity | The two are close: alike, about one matter, or easily confused. No direction. |
| `leadsto` | 1, follows | One follows from the other: cause, result, dependency, implementation, replacement. |
| `contains` | 2, membership | One is a part of the other, or both are parts of one memory. |
| `express` | 3, expresses | One states something of the other: a note, an example, an attribute, a definition, a source. |

An arrow has a forward name and, unless it is symmetric, an inverse, as in
his `SSTconfig` files: `cause` reads "causes", `cause-by` "is caused by".
It is stored by its forward name, from the bead the forward name is said
of: `A cause B` is an edge from A to B. A judge names the arrow from the
new bead's side, the forward name or its inverse, and the name says which
way it runs, so there are no direction codes to settle separately. The
arrows of `near` have one name and no direction, and are stored from the
smaller ID to the larger. A `near` arrow whose name starts with `!` says
that two are *not* alike, as his files mark it: nearness is never completed
through it.

| Arrow | Inverse | Type | A judge gives it when | Names from |
|---|---|---|---|---|
| `cause` causes | `cause-by` | leadsto | what one describes brought about what the other describes | SSTorytime |
| `result` results in | `result-of` | leadsto | the other is what came of an action, a fix, a call or a test | SSTorytime |
| `enables` | `enabled-by` | leadsto | one had to be in place for the other to happen | SSTorytime |
| `implem` implements | `implorg` | leadsto | a step carries out a decision, a plan or a request | SSTorytime |
| `repl` replaces | `repl-by` | leadsto | a later statement on the very matter replaces the earlier: a changed date, a corrected figure, a reversed decision | SSTorytime |
| `withdraws` | `withdrawn-by` | leadsto | a later statement takes the earlier back and puts nothing in its place | engine |
| `has-pt` has a part | `pt-of` | contains | one is a whole, a plan, a list, a meeting, and the other one of its items | SSTorytime |
| `same-memory` | | contains | the two are pieces of one message or document, or of one account its author runs on at one sitting | engine |
| `consists` consists of | `mkpt` | contains | not given by a judge: a group bead's edge to each member | SSTorytime |
| `note` note/remark | `isnotefor` | express | one is a note or remark about the other | SSTorytime |
| `e.g.` has example | `ex` | express | one is an example of what the other says | SSTorytime |
| `i.e.` in other words | `clarify` | express | one says the other in other words | SSTorytime |
| `attr` has an attribute | `attr-of` | express | one states an attribute of what the other is about | SSTorytime |
| `def` defined as | `def-of` | express | one defines what the other names | SSTorytime |
| `source` has source | `source-of` | express | one is where the other came from | SSTorytime |
| `solution` potential solution | `issolution` | express | one is a potential solution to a problem the other states | SSTorytime |
| `answers` | `answered-by` | express | one answers a question the other asks | engine |
| `confirms` | `confirmed-by` | express | a later statement says again what the earlier says | engine |
| `see` see also | | near | both are about one particular matter, and nothing above holds | SSTorytime |
| `sim` similar to | | near | the two say much the same of different matters | SSTorytime |
| `!confuse` don't confuse with | | near | the two are easily taken for one, by a name or the same words, and are not | SSTorytime |
| `!contradicts` | | near | the two cannot both hold, and neither replaces or withdraws the other | engine |

The directory is the table `arrows`, which a host may read; it changes only
with a migration. Five arrows are this engine's own, written in the form his
files use for a user's additions: `withdraws` (a promise withdrawn, in his
Promise Theory), `same-memory`, `answers`, `confirms` and `!contradicts`.

Two arrows **end currency**: `repl` and `withdraws`. A bead of source
content is **current** while no `repl` or `withdraws` edge points at it.
Nothing else makes a bead stop being current. In particular a
contradiction does not: Burgess keeps a contradiction as a difference that
each observer assesses for itself, and so does the engine. Both statements
of a `!contradicts` stay current, and the dispute is **open** for as long as
they both are.

What is taken from his implementation and what is not:

- **The four types and named arrows within them**, with forward and inverse
  names, are his. His short names are used as he gives them.
- **Sequence is the store's, not a judge's.** His `(then)` arrow, and the
  `_sequence_` sections his text tool writes, join each event to the next
  in the order of the stream. The store holds that order already, as each
  bead's time and `seq`, so a judge adds only what order alone does not
  say. A relationship is never made from chronology alone.
- **Nearness is not completed.** SSTorytime closes cliques of `near` arrows
  (A near B and B near C makes A near C). His own paper on knowledge
  representation holds that transitivity cannot be promised for an
  arbitrary association, and invariant 4 says a relationship is judged,
  never inferred. Completing nearness is a view a host may compute.
- **A link has no context and no weight here.** His links carry both. The
  context of a judgment is its read: the call, which names the beads shown
  and their scopes. Weights are a host's.
- **One arrow for a pair in a read**: the one a reader most needs. His
  graphs allow several, and a pair judged again may gain another.
- **`wrongabt` is not offered.** "Is wrong about" asserts which side is
  wrong, which a judge cannot know; a dispute is recorded as
  `!contradicts`.

Sources: Burgess, *Spacetimes with Semantics (III)* (arXiv:1608.02193),
section 5.4.9 and table 1, and section 5.6.3 on negative associations; *A
Spacetime Approach to Generalized Cognitive Reasoning in Multi-scale
Learning* (arXiv:1702.04638), table I; *Testing the Quantitative Spacetime
Hypothesis using Artificial Narrative Comprehension (II)* (arXiv:2010.08125),
the four types as applied to narrative; *Spacetimes with Semantics (I)*
(arXiv:1411.5563); the *Book of Promises*
(`markburgess.org/BookOfPromises.pdf`) on incompatible and withdrawn
promises; and his code: `pkg/SST/SST.go` of
SemanticSpaceTime, and `SSTconfig/arrows-*.sst` and `docs/N4L.md` of
SSTorytime.

### What the judge writes

| Thing | What it is |
|---|---|
| Verdict | One row for every pair the judge was shown, whatever it said: the type of the arrow it gave (`near`, `leadsto`, `contains`, `express`) and the arrow, or `none`, or `unsure`. It holds no text. `unsure`, and a pair that was never shown, are not a no. |
| Edge | An arrow from one bead to another, with its type. An edge has no state and no weight, and is never changed or deleted. The same arrow between the same two beads is one edge, however often it is judged. |
| Group bead | A bead that marks several beads as parts of one memory, in one message or across messages: a hub, as Burgess builds one in his narrative work. `consists` edges run from it to each member. |
| Name link | Two different names for one entity, each kept as the byte range where it stands in its own chunk. The same two names linked again are one link. |

A chain has one head and never branches: a bead is replaced or withdrawn at
most once, and a statement ends at most two beads, all with one arrow.
The edge runs from the later statement itself to each bead it ends. The
beads of an open dispute are both shown to the judge first, for as long as
the dispute is open.

### A judge read

**What is queued.** Admission queues each chunk's bead for the judge, due
after `debounce_ms`, so that what arrives together is judged together. A
tool call's bead is queued when a model's record of the call is stored: a
judge is shown that record and never the tool's own text. `core-memory
read queue <scope>` queues the beads no judge has read, and with
`--reread`, those that only another judge than the configured one has. It
leaves a bead the judge would pass over (below).

**What one read takes.** One judge reads in a workspace at a time. A read
takes the bead that has waited longest and the beads waiting with it whose
time lies near its own, up to `max_new_beads`: within three and a half
days, or within half of `window_ms` where that is set, so that each lies in
the window of the others. Beads further apart are read in turn, and the
later one meets the earlier as a stored bead. A chunk's bead waits for its
chunk to be read, so the judge is shown its type; it waits at most
`max_wait_for_reads_ms`, and not at all when no reader is configured. A
bead that was part of a read that failed is read alone from then on.

A bead that comes up with no other to be read with, because none lies near
it or those that do are still owed a judgment themselves, is no pair. It is
settled without a call: no receipt is written and nothing is counted
against a budget. Its pairs are read when the beads near it are judged,
with it in their window. It was never read as new, so `read queue` queues
it again, and it is settled again without a call unless a pair is still
unread.

The work a read was handed out is held under a lease, and whatever settles
or stores for it names that lease. A worker whose lease ran out, and whose
beads were handed to another, stores and settles nothing for them when its
reply comes at last.

**What it passes over.** A config may name types of the vocabulary that the
judge is not to read as new (`pass_over_types`), such as one for greetings
and thanks. The mark is the type a reader gave the chunk: the latest row of
`chunk_reads` for it. Nothing more is stored, and nothing is dropped. A
chunk's bead whose latest read gave one of those types is not read as a new
bead: the permit withholds it and says why, its work is done, and no call
is made for it. Where every new bead of a read is such a one, no call is
made at all and no receipt is written.

One question goes unasked that way: what the bead relates to among the
beads before it. Everything else is as for any bead. It is stored, searched
and recalled. It is chosen by time for the windows of the beads read after
it, and for what followed a check's statement, and takes verdicts with
them. A read that passes a bead over shows it in its own window, beside the
new beads it was claimed with: no read of its own will show it to them. So
a short answer is read beside the question it answers, whatever a reader
made of the question. Leaving such a bead out of windows as well would
save little, since small talk is short, and could lose a reading: a reader
may take a question for small talk, and its answer may be a few words that
say nothing alone. The saving is the call that is not made. The pairs with
earlier beads were never shown, and a pair that was never shown is never a
no.

A bead is passed over only where nothing that follows it was read first. A
bead is queued as it arrives and is left out of windows until its own turn
has come. So where a judge read a bead of a later time as new before this
one's turn came, as where this one arrived late or its reader was slow,
that read did not show this one, and no read to come would show the two
together. Then this one is read as any other, and what is passed over is
not a matter of which worker was quicker. A later bead that was passed over
itself is no such read: what it relates to among the beads before it was
not asked, and this bead is one of those. What follows is looked for as a
window is: by time, among beads that may be shown, no further than
`window_ms`, and among no more beads than a window is found among.

Only a type a reader gave passes a bead over. A chunk no reader has read is
read by the judge, as is one that waited `max_wait_for_reads_ms` and was
judged without a type, one whose latest read abstained, and every tool
call. A reader is told to give a type only where the chunk itself states
what the type's definition describes, and that abstaining is a correct
answer, so a message it is unsure of has no type and is read. The latest
read decides, when the bead's turn comes and when `read queue` is run. A
bead that was read as new stays read, whatever a later reader makes of its
chunk.

A repair, a check and the read of a pair an operator named pass nothing
over: a repair shows the beads of its first call again, a check the
statement its arrows run from, and a pair is its two beads.

`read queue` leaves such a bead as it is while the list names its type: the
judge would pass it over again. Once the type is out of the list, or a
changed reader has given the chunk another type or none, `read queue`
queues it, and its read is of the beads it was never read with: those
before it. The list is no part of the judge a reading is recorded as made
by, so changing it has nothing read again by itself. `read queue` does not
look for what was read first. A bead of such a type that was stored while
no judge was configured, and is of an earlier time than beads a judge had
read by then, is left as the others are, and was not read beside those.

The engine has no such type of its own and decides none. The vocabulary
is the host's and so is the list, which is empty unless a config fills it;
a key that is not a type of the vocabulary is refused when the config is
read. With no reader configured no chunk has a type, and nothing is passed
over.

**What it is shown beside them.** The window is chosen inside the permit,
under the workspace's lock, by time and by what the sources name: the live
beads of source content whose time lies between the new beads, and those
before the earliest or after the latest, nearest first. The window holds
`max_window_beads` beads (48), up to a third more where it keeps its start
(below), and at most `max_window_bytes` of content: it ends at the first
bead that would pass either its length or the bytes. Those two are the only
limits on how long ago a bead chosen by time was written: a memory written
months before is shown when nothing lies between. `window_ms` sets a limit
in time as well, before and after, for a host that wants one. It holds the
beads chosen by time, not those of open disputes or of named events.

The window had such a limit, of seven days, until engine version 2.6. A
stream busy enough to fill the window within seven days never met it. A
slower one lost what a judge most needs to be shown: in a conversation
taken up once a week, no memory of one week stood beside the next, so no
plan was ever read with what became of it. The store reads no further than
fifty beads for each of `max_window_beads`, nearest first, to find the
ones it may show. Where they may be shown the first few are enough, and
the read stops there. Where most may not, as with tool calls no model has
read or the beads of a paused scope, the window comes up short and the
read does not grow with the store. The beads of
open disputes come before them, most recent first, up to
`max_conflict_beads`. Between the two come the beads of the events a new
bead's source names in its own scope, as what it is a revision of
(`revision_of`), replies to (`reply_to`) or belongs under (`parent`),
however far apart in time they are, up to four for each new bead. Each
event named is given a bead before any is given a second: an earlier
version of many chunks does not take the places of the message its source
says the new one answers or belongs under. Through engine version 2.6.2 it
did, and a note written in a session, sent with the turn that wrote it as
its `parent`, was read beside its own earlier versions and never beside
that turn. What is left over goes first to what the bead replies to and
belongs under, since a version its source replaced is shown as no longer
current and a judge ends nothing there. Of one event the latest revision
comes first, in the order of its chunks. The source said the two are
related, so the judge is shown them; how they relate is still the judge's
to say. A source that names an event this way is how a document
that was replaced, such as a report attached again under the same name,
meets its earlier version once they are hours apart. That the earlier
version is replaced no longer waits for the judge: the source said it, and
[the engine acts on it](#what-a-source-revised). A bead that is itself
waiting to be judged is left out. Its pairs are read when its own turn
comes, with these beads in its window, so a pair is read once, whichever of
the two arrived first. So is a bead this judge has already read with every
new bead: that happens when beads stored before there was a judge are
queued after later ones were read beside them. A pair the limits kept out
of every window was never shown, and nothing is recorded for it.

A window keeps its start. One of exactly 48 beads would open with a
different bead at every read, and no read would send what the read before
it sent. So where no bead that may be shown stands after the first new one,
in time and then in order of arrival, the window reaches back to the bead
that the judge's last read opened with, passing over those of disputes and
named events, which are shown wherever they lie. To do so it holds more
than `max_window_beads`: a third more at most, 64. Where that bead has no
room, or may no longer be shown, the window starts again at
`max_window_beads`. Whatever a window of `max_window_beads` would hold is
shown at every read, as it was. What is new is that many reads open with
the text the read before them opened with, which a provider that keeps what
it was sent [can charge less for](#the-four-steps-of-a-call), though not
every such read does. `max_window_bytes` is never passed: where the bytes
do not reach back to that bead, the window holds the nearest that fit. The
read a window runs on from is looked for among the workspace's last eight
judge reads. A statement that arrives late, written before beads already
judged, has none, however much later those were written and whether or not
`window_ms` leaves them out: its window is the nearest on both sides of it.
Finding that no such bead stands after it reads no further than the window's
own search does, fifty beads for each of `max_window_beads`. Where more
than that stand after the first new one, as when that many are queued to be
judged, the window does not grow.

Each bead is decided on its own: it is shown only while its scope is active
and has granted the judge's destination. The permit locks the workspace,
reads the text and writes the receipt, as it does for any other model call
(see [The four steps of a call](#the-four-steps-of-a-call)). A judge's
receipt names every bead shown and has no scope of its own. The beads of a
repair are named, and so are the beads held arrows are about, for their
check. They are shown all together or not at all: if one may not be
shown, nothing is sent, no receipt is written, and the work waits. A check
is also shown what its first read showed between those beads and the
arrows' source, each decided on its own: one that may no longer be shown
is left out.

**How a bead is shown.** Each bead has a handle: `B1`, `B2`, ... for the
window and `N1`, `N2`, ... for the new beads. The beads are written as one
list in the order of their times, the new ones among the others, so that
the judge reads what happened in the order it happened: a new bead that
arrived late stands where its time puts it, before the stored beads that
came after it. After the list the new beads' handles are named again, as
the ones to judge. With each bead come its time and how precise that is,
the kind of source, opaque handles for its scope, its author, its message,
its thread and its session, where it stands in its message, what it
replies to, belongs under or is a revision of if that is shown, its type
if a model read one, whether it is still current, the
arrow by which it already replaced or withdrew another (`chain`), and its
group. A message's bead is shown with its chunk's text. A tool call's bead
is shown with its tool, and the action, outcome and status a model wrote of
the call.

**What it answers.** One entry for each new bead: the beads it is related
to, each with an arrow, and the beads of which the judge could not tell. A
relationship has a new bead at one end or both; of two beads of the window
the judge says nothing, since they were read when they arrived. The judge
is not asked to compare pairs. The pairs are the engine's bookkeeping:
every bead shown beside a new one makes a pair with it, and a pair the
judge reported nothing of is a `none`: it was shown both and found no
relationship. The arrow is named so that "the new memory *arrow* the other" is
true, which settles its direction: `repl` when the new bead replaces the
other, `repl-by` when the other, a later statement that arrived first,
replaces it.

**How it is told to read.** Since rubric revision 6 the judge is told to
read the memories through first, as one account of what was said and done,
and to find what develops in it: something said earlier that a later
memory takes up, a plan or a question and what became of it, a problem and
its fix, a fact that changes. For each new memory it asks first what that
memory takes up from anywhere before it, and what after it takes it up,
however far, and then looks at the memories beside it in the same way. The reason is who reads the result. The store
keeps the order of a conversation, so someone who finds a memory can read
on from it. Nothing but a relationship leads to the other end of a
development that stands far off, with other talk between.

Since rubric revision 10 it is also told that what prompts a memory is
often not what it is about. Someone is talked round, and the decision they
give up was made earlier; someone is asked how a piece of work is going,
and the goal they report on was set earlier. The memory beside the new one
explains why it was said, and a judge that relates the two may stop there:
on one host's judge a change of mind was related to the remark that brought
it about and not to the decision it changed, so nothing was replaced, and
a report of progress was related to nothing before the question it
answered. The instructions ask for both ends, and say that a report of slow
progress ends nothing.

Revision 5 told the judge to compare each new memory with every other, and
that most pairs have no relationship. A judge under it went from each
message to the one beside it. Read over a long conversation, it joined
each question to the answer that followed, which the order already says,
and gave nothing to a remark that took up what had been said many messages
earlier. The long threads of `eval/adversarial` (J19 to J21) hold that
shape in our own words.

Revision 6 put the reading first and left the comparison of pairs as the
task around it: the judge was still told to judge each new memory against
every other, and the rules still spoke of what a pair takes. Since
revision 7 the instructions do not speak of pairs. The judge is asked what
each new memory is related to, and the rules of the reply say only what a
reported relationship may join. They also no longer tell it to expect
little: a new memory is said to be often related to others shown, where it
was said to be related to few.

Three rules say what an arrow may claim. An arrow that says something was
done, or came about, needs a memory that says so: a plan, an offer, a
promise or a "maybe" is not the thing done, and agreeing to do something
is not doing it. So `implem` is for a step reported as taken, and more
said about a plan is a part or an attribute of it. `confirms` is for a statement checked, doubted and upheld, or borne
out: saying a thing again confirms nothing. And what one person says of
another's plans is the speaker's statement.

The rubric also says what a relationship is not. That one message answers,
thanks or reacts to another, or comes next in a conversation, is already
kept as structure (`reply_to`, thread, session, the times), and is not a
relationship by itself: that one replies to or mentions the other is not
`leadsto`, and a question and its answer are not `leadsto` either. Since
revision 6 `answers` is for a question that waited: its answer comes after
other messages, on another day or from another source. An answer that only
follows its question takes no arrow. The engine's first live run showed
why such a rule is needed: without it, most of what the judge wrote joined
a message to the reply next to it.

Since rubric revision 3, messages by different people are never parts of
one memory, and two statements that give different values for one fact are
related whether or not either mentions the other. Since revision 4, which
brought the arrows, that relationship is `repl` from the later statement
when it changes or corrects the earlier, and `!contradicts` when either
could still be right: both then stay current. Under revisions 2 and 3, a
contradiction was a label on the chain, which made the later statement
current by recency; in six runs of `eval/adversarial` the judge called such
a pair `express` five times. Revision 5 shows `revision_of`: the earlier
version of a document or record that its source replaced with this one.

Two memories take every arrow that holds between them. A later statement
may have been said because of an earlier one and also have its fact from
it, and each is an arrow of its own: an edge, and a verdict row. Until
rubric revision 7 a pair took one arrow, the one a reader most needed by a
fixed order of the four types. Where two arrows held, which one a judge
gave changed from run to run, and what the other said was lost.

Three things are refused, since they cannot be said together: an arrow of
a memory the same reply cannot tell of, one arrow both ways, `!confuse`
beside another arrow, since it says the two are not about one thing, and
`!contradicts` beside an arrow that replaces or withdraws. An arrow given
twice is given once.

The provider holds the reply to its shape: an arrow is one of the
directory's names, forward or inverse, of every arrow a judge may give. A
provider holds an enum value to its list but not to its case, so an arrow is
read whatever its case, as a tool call's status is. The adversarial run of
2026-11-20 (`eval/adversarial`) lost 46 of its 64 judge calls to replies
the provider let through and the validator refused, under the codes and
labels of revision 2; revision 3 made the shape exact, and revision 4 keeps
it so with one field.

A reply is rejected whole, and repaired once, if it is not of that shape,
if a new bead has no entry or two, if it says of two memories what cannot
be said together, or if what it says would break a rule of the store:

- an arrow is not one a judge may give;
- a bead that is no longer current replaces or withdraws, or is replaced or
  withdrawn;
- a bead is ended twice, a statement ends more than two beads or both
  replaces and withdraws, or statements end each other in a circle;
- its `same-memory` answers would make two recorded groups one, join
  two beads of which it says it cannot tell, name two beads of
  different events that were written more than a day apart, or join two
  such through others, unless one recorded group already holds both;
- a name link joins beads that were not compared, or a tool call, which
  has no text to copy a name from.

The judge is asked to answer each pair of new beads in the entry of the
later one. A reply that answers it in the earlier one's entry says the same
thing, with the arrow named from the other side, and is read as that
(judge validator revision 5): which entry holds a pair changes nothing of
what was judged, and rejecting such a reply cost a second call for one read
in three where measured. A pair answered in both entries is one answer if
the two agree, and a pair answered twice if they do not.

A group is one memory, and `same-memory` joins. Beads joined by it,
directly or through one another, are one group, together with the group
any of them already belongs to. The verdict of every two of them that the
read is about is `same-memory`, whether or not the reply gave it for those
two: it can be read no other way. So a judge may tell an account as one is
told, each bead joined to the one it carries on from.

Until judge validator revision 7 a reply had to give `same-memory`
between every two beads of a group, which the instructions never said.
Revision 7 dropped that for a group already recorded and kept it among
beads that belong to none, and that was half of the fault. Several new
beads of one account, read in one call and joined each to the one before,
were still rejected on a host's judge and asked again, with a second call
that listed every two of them. Revision 8 treats both alike. The one
refusal left was of two groups that are already recorded: a bead belongs
to one group, so two are never made one.

**One memory is one telling.** A group is for what was said once and
reached the store in pieces: the chunks of a long message, or an account
its author ran on across several messages at one sitting. It is not for a
matter someone comes back to. What a person says of their search for a
flat on Tuesday and again on Thursday are two memories, and the second
takes the arrow that says how it relates to the first: it reports on it,
changes it, or ends it. A reply that only joins them records none of that.
The two read as parts of one account, with no order between them, and
where the later one ends the earlier, nothing is ended: the earlier one
stays current until an arrow says otherwise.

The instructions said "one account that its author runs on across
messages", and judges read that widely. In our own hard cases a cheaper
judge made one memory of three messages about a knee over six days, where
the last ends the first. On conversations no one here had read, a judge
made one memory of statements from several conversations, weeks apart,
and two different matters with them. So the instructions now say "at one
sitting" (rubric revision 14), and the validator holds a reply to it
(judge validator revision 9): `same-memory` between two beads written
more than a day apart is refused, and the repair is told to give the
arrow instead. So is a reply that would make one memory of two such
without naming them together, by joining them through others. A group
already recorded is no exception: a bead joins it only within a day of
every member of it the read was shown. Chunks of one event are one memory
whatever their times.

A day is a wide margin and meant as one. In every store measured, the
longest pause between one member of a group and the next was under an
hour or over a day, with none between. A group already recorded keeps its
members, whatever an earlier read made of them: nothing stored is
rewritten, and two beads one group already holds are not held to the day.
A reply is held for what it adds. So three statements a day and a half
from end to end are not one memory, whether one read took all three or a
later read took the last of them. A member of a group that lies further
back than the read was shown cannot be measured against.

A name is looked for in its bead's text as a reader's quote is in a
chunk's, loosely and by the same rules (judge validator revision 4), and
its range is of the text as the source wrote it. A name that is not found,
or two names that are the same, fail the first reply. On the repair they are dropped and
counted (`names_rejected`), as an unfound quote of a chunk read is. If the
repair is rejected too, nothing is written, the pairs stay unjudged, and
the beads are tried again alone.

The problems quote the reply, so they go back to the model and nowhere
else. What kind each one was is a code from a fixed set, and the round's
log line lists the kinds its rejected replies had (`reply_faults`), a first
reply that the repair put right included: `not_json`, `shape`,
`unknown_memory` (a handle the entry may not answer for or about),
`relationship` (an arrow not allowed), `answered_twice`, `missing_entry`,
`not_current`, `chain`, `group` and `name`.

### What a read stores

One transaction, under the workspace's write lock, stores a row for the
read itself, the verdict rows of every pair, one for each arrow given or
one that says `none` or `unsure`, the edges, the group beads with their
edges, and the name links. Something is stored only for a bead the
call's receipt names, that is still live, in a scope that is still active,
and whose work this call still holds under its lease: a bead erased while
the judge was reading, or handed to another worker, gets nothing. A new
bead whose scope stopped being active is put back in the queue, its attempt
given back, so that no lease is left behind to keep other judges out of the
workspace.

A verdict row holds the two beads in time order, the scope of each, the
arrow and its type, an explicit direction, the rubric and binding
revisions, and the pair's `columns` as they were at that moment: the gap in
time, whether the beads share a scope, an event, a thread, a session or an
actor, whether one replies to the other, how many identifiers and URLs
they share, their kinds and types, and whether each was current and new to
the judge. The columns are numbers, flags and vocabulary keys. They are for
a host that learns which pairs are worth showing a judge. Nothing in the
engine reads them back.

A chain grows at its head. When a read is stored, an arrow that ends
currency is written only if its source and each bead it ends are still
current, and its source ends no beads with the other arrow, has room for
these, and does not already wait with another held arrow. Otherwise the
verdict is kept and noted: `not_current`, or `chain_taken`.

An arrow that ends currency changes what a reader takes as current, so it
is not written by the read that gives it. It is held, its verdict is noted
`awaits_second_read`, and a check is owed. A contradiction is held the same
way. It ends nothing, but it is shown first to every later read while both
statements are current, an answer reports it, and an edge is never deleted:
one that should not have been written stays for good.

**The check.** A check is a second read with a question of its own. It is
shown the source as the new memory, the beads the held arrows are about,
and the beads of the first read that lie between them in time, all in the
order of their times. It is asked of each memory shown beside the new one
whether that memory still stands now that the new one has been said, and
has to answer for each: `stands`, `replaced`, `withdrawn`, `disputed` or
`unsure`. It is not told what the first read said, nor which of the
memories an arrow is held for. Its instructions are its own, and about a
third as long as a read's.

**When a check is made.** Not at once. The read that holds an arrow has
seen the statement and what came before it. Whether the statement ended
anything is often settled by what is said next: the change is confirmed,
explained, or quietly contradicted by someone who goes on as if nothing
had changed. So a check waits, a day by default (`check_after_ms`), and is
shown, beside the beads the arrows are about and those between, up to
twenty-four beads that follow the statement in time
(`max_check_later_beads`), nearest first. `window_ms` limits what a first
read is shown and not these. A check is rare, so it can be shown a good
deal. They are shown for an arrow a read of the judge's own held, and for
no other: a statement that waits only with arrows of pairs an operator
named is shown none (see
[A pair an operator names](#a-pair-an-operator-names)). The permit decides
this from the reads that held the arrows, so it holds whoever asks for the
check. Each of those is decided on its own, as a bead between is. The check
answers for them as for any bead it is shown, and nothing comes of that
answer: only a held arrow is settled by a check. A statement has one check
for all its arrows, so where one is added to a statement that waits, the
check is put off until the new one has waited too.

Until its check, a held arrow ends nothing. The earlier bead is current,
and the verdict noted `awaits_second_read` is what tells a reader of the
store that a change has been proposed. An answer to recall says so too:
the earlier bead lists the arrow and the later bead as `proposed`, and the
later bead is in the answer as a bead one step away, as it would be along
a written arrow. So a correction is in front of the caller from the moment
its first read is made, marked as not yet confirmed, and no arrow is
given for it, since none is written. A maintenance pass that has decided it is time,
a host's own or an operator's, does not wait for the clock:
`core-memory read checks` makes every waiting check due, in one workspace
or in all, and the judge then makes them. A check that was put off, by a
day's budget or a plan's limit, or that failed and waits to be tried again
is left to its own time. The engine needs no
host for any of this: with nothing else asking, each check is made when
its wait is over. `check_after_ms = 0` makes each check as soon as its
arrow is held, which is what the engine did before.

Deciding later is slower and safer. An ending is never undone, and the
one read that sees a statement arrive is the worst placed to know what
became of the matter.

**What a judge ends.** A judge is told to end a memory only with a
statement that memory can no longer be true beside: a different value for
the same fact, the very decision reversed or given up, the very problem
reported over. That is the
question both reads are asked since rubric revision 11: whether what the
earlier memory states can still be true, as it stands, now that the new
one has been said. Until then both were asked what a reader should now go
by, and the newest news on a matter is always that. On a conversation no
one had read, a judge took a report of progress for the end of the
conditions it bore on, and its check agreed. Good news, a step
taken or a milestone reached makes an end likely and does not say it: the
trouble may be there still, and a plan that is going well is still the
plan. Such news takes the arrow for what it reports, and the earlier
memory stays current beside it, where a reader sees for themselves how far
things have moved. Where careful readers could disagree whether an earlier
memory is over, it stands. The cost is on the other side: a judge will
leave some memories current that a bolder one would have ended. An ending
is never undone, and a memory left standing can still be ended by a later
statement that says so. None of this holds for a source's own revision,
which ends the earlier version whatever the two say
([What a source revised](#what-a-source-revised)).

An ending is not reasoned out either (rubric revision 12). The later
memory has to speak of the very thing the earlier one states, by name or
by pointing back at it in few words, and say what has become of it.
Revision 11 was not enough for this, on the host's judge that had shown
the fault or on ours. Someone who had twice said they were still looking
for premises was later asked what they liked about running the business,
and answered. The host's judge and its check took the earlier statements
as replaced, and reasonably: the two cannot both be true. Replayed on
Claude Opus 5.5 from the host's record, under revision 11 the check still
did so, though the first read no longer proposed it. But nobody had said
how the looking came out. The answer took a state of affairs for granted,
and the end of the search was the judge's own conclusion. Where a judge gets
from a memory to the end of another only by reasoning to something the
memory does not mention, nothing is ended. The two are related for what
was said, or put in dispute if they cannot both hold, and both stay
current.

Until rubric revision 8 the second read was a first read made again on
those beads: asked what the new memory is related to. A judge then gave
the relationship that stood out, such as what the message between the two
had brought about, and left the held arrow out. It had not said the arrow
was wrong. Leaving it out counted as a no all the same, and a replacement
that a first read gave twice over was written neither time. A read may
leave a relationship out. A check cannot leave its question unanswered: a
reply with no answer for a memory is rejected and asked again.

A change of mind is often said in words that only the message between the
two explains: "OK, you've convinced me" replaces nothing that can be read
from the two statements alone. So a check is shown what lay between them.
What the first read showed from before the earliest of those beads is not
shown again. What followed the statement is, whether or not the first
read saw it, as said under "When a check is made". It is a check of those
arrows, not a read of the window: shown the whole window, a judge gave an
arrow that
needs no context less often than when shown the two statements, and read
the open disputes of the workspace again with every arrow.

Each bead a held arrow is about is settled on its own, and what is written
is what both reads support:

- **Both end it:** it is ended, with the first read's arrow. The two may
  differ on whether something takes its place (`repl` or `withdraws`), and
  it is ended either way.
- **Both find the two at odds, and at least one leaves it unsettled:** the
  contradiction is written, and nothing is ended. That is a contradiction
  the check gives again, and it is also a bead one read ended and the
  other only put in dispute. Both found that the two cannot both be gone
  by, and one of them did not take the later statement to settle it.
- **The check says it stands, or cannot tell:** nothing is written.

So nothing is ended that two reads did not end, and nothing is put in
dispute that two reads did not find at odds. A bead that only the check
ends or disputes, of which no arrow was held, stays as it was. One check
settles every arrow its statement waits with, the one that would end beads
and its contradictions, and `pending_chains` holds a row for each of the
two kinds.

A check settles what it was asked about. An arrow held for a statement
whose check is already under way makes that check owed again: the judge
that is reading was not shown the bead the new arrow is about, so its
reply settles nothing, and the next check is shown every arrow the
statement waits with.

A check stores a verdict for each bead it was shown beside the source: the
arrow its answer names, `unsure`, or `none`. **At a second read, `none` is
the check's answer that the bead stands**: the source neither ends it nor
is in dispute with it. It does not say that the two are unrelated, which a
check is not asked, and what the first read said of them is unchanged. A
verdict whose arrow is not the one written is noted `second_read_differs`.
A check writes no other relationship. This rule is the setting `second_read`,
which is on unless it is turned off. With it off, an arrow that ends
currency and a contradiction are written by the read that gives them, as
every other arrow is, `confirms` included.

Arrows that share a bead are settled in order. An arrow that ends currency
and shares a bead with one that waits for its check waits too:
written at once, a withdrawal of a statement whose own replacement waits
would end that statement first, and the replacement could then never be
written. Held arrows are checked in the order they were held, and one
that shares a bead with an earlier held arrow waits for it, unless that
one was set aside as failed. A chain given in one read is so written
from its oldest statement on. A held arrow that can no longer be written
when its turn comes, because a bead it is about was ended meanwhile or its
source took the other arrow, is dropped without a call, and its first
verdict keeps its note. A contradiction ends nothing, so nothing that
became of its beads keeps it from being written. A check settles its held
arrows only once what it says may be stored about every bead they are
about. If the scope of one of them stopped being active while the check
was made, nothing of it is stored, the arrows stay held, and the check is
owed again without counting an attempt, as a new bead in a stopped scope
is.

A group is what the judge joined with `same-memory`. The beads joined,
directly or through one another, join the one group any of them already
belongs to, or a new group is made of beads that belong to none. A stored
bead that belongs to no group joins with them. A `has-pt` arrow makes no
group: the whole and its part stay memories of their own.

A pair is read once by a judge. When beads are queued again for another
judge, with `read queue --reread`, its verdict on a pair is a new row
beside the first, under its own binding revision. Neither replaces the
other: a later `none` is evidence against an edge for whoever weighs edges,
and the edge stays. An arrow both judges give is one edge, a name link both
give is one link, and a second judge cannot end a bead that is already
ended.

The judge's work follows the same rules as a reader's (see
[The queue](#the-queue)): put off without counting an attempt when no bead
may be shown, counted once a call was made, tried alone after a failed
read, and set aside after `max_attempts`.

### What an erase does to relationships

Erasing an event erases its beads as before: they stay, as IDs. For what a
judge said of them:

- **Verdicts** about an erased bead are deleted. Their columns were
  computed from its content.
- **Name links** to an erased bead are deleted, and so is an arrow that
  waits for its check. The check goes with it, unless its statement still
  waits with an arrow about other beads: then it is owed again.
- **Edges stay.** They hold IDs, and a link to a tombstone says only that
  there was one. So what an erased statement replaced or withdrew does not
  become current again, and erasing a bead in the middle of a chain leaves
  the chain as it was.
- **A group bead** is marked erased when its last live member is.

After an erase the tables take no new verdict, edge, held arrow or name
link about the erased bead, whoever writes it.

### Pairs beyond the window

The engine's judge reads a bead only against the beads near it in time
and those of the events its source names.
Finding pairs across the whole store, ranking them and judging them is a
host's work: memoriesQL does it over the tables it reads, with judges and
tables of its own. The engine keeps nothing for it but what any host may
read: every verdict, a no included, with the pair's columns.

### A pair an operator names

Two statements far apart, with other talk between, never stand in one
window, so the judge is never asked how they relate. The engine does not
go looking for such pairs: its code picks no pair, and a score is never
evidence. An operator who knows of one can name it:

```bash
core-memory read pair --workspace demo --request review-1 <bead> <other>
```

The judge reads `<bead>` as the new memory beside `<other>` and no other
bead. In code this is `Engine::judge_pair`. It is an operator's command,
as queueing and retrying are, and is not served over HTTP. A host that
finds candidate pairs by a search of its own is the one that proposed
them; the engine records that an operator asked, and what the judge said.

**What is the judge's, as in every read.** The binding, the instructions,
what a reply must hold, the one repair of a rejected reply, and how a
reply is stored. The caller gives two IDs and a name: no text, no verdict,
no model and no instructions. The pair gets a verdict whatever the judge
said, and `unsure` is stored as `unsure`.

**What is checked before anything is sent.** The permit of every judge's
call: each of the two beads is shown only while its scope is active and
allows the judge's destination, the day's budget is checked, and the
receipt is committed first. Both beads are shown or nothing is sent. The
repair and the check are permitted the same way, each on its own.

**One request, one read.** A request has a name its operator chose, and
`nominations` keeps the name with its two beads and the ID its read's
receipt will take. A receipt has one ID, so the pair cannot be sent twice
under one request, whoever asks and whatever became of the first call.
Asked again, a request makes no call for the pair and is answered from
what is stored. The same name with other beads is refused. A call whose
end was never recorded may have been sent: the request stays `in_doubt`
and is not read again. Sending those two beads once more is a new
decision, and takes a new name. That is a new read with a check of its
own: what an earlier request was given, its check included, stays that
request's answer, and an earlier request makes no call for a later one.

**A lease of its own.** The pair's work is a `work` row of kind
`pair_read`, written already held by the worker that asked. No queue
worker is handed it, and its settlement names its lease, as every
judge's does: a worker whose lease ran out stores nothing. It counts as
the one judge that reads in a workspace at a time, so a request made while
a judge reads is told `judge_busy` and stores nothing, and the queue's
judge waits while a pair is read. No other queued work is taken. The row
is deleted when the read ends, however it ends. One whose worker never
made the read is taken up when the request is asked again, or deleted
then if the request can no longer be read.

**What it would end waits for its check, always.** An arrow that ends a
bead, and a contradiction, are held for the check described under
[What a read stores](#what-a-read-stores), whatever `second_read` is set
to. A pair from far apart is read without what lay between and without
the open disputes of the workspace, so nothing it would change is changed
on one read. The command makes the check at once when its turn has come;
otherwise a queue worker makes it, and the request asked again gives it
its turn while it is still owed. It does not wait for `check_after_ms`:
naming a pair asks for its check now, as a maintenance pass may for any
check, and the statement was stored before it was named. A check
that says the earlier statement stands, or cannot tell, writes nothing,
and the earlier statement stays current. An ending that is confirmed is
one edge, under the check's own call.

**The pair and no other bead, in every call.** The read shows the two
beads. So does the repair of its reply, and so does the check: the same
two, with nothing between them and nothing that followed. A check of the
judge's own is shown what was said after its statement, because the read
that held its arrow had seen what came before. No one named those beads
here, and code adds nothing to a pair it did not pick. The permit decides
it, from the read that held the arrow, so it is as true of a check a
queue worker makes a week later as of the one the command makes at once,
and no setting is needed for it.

A statement has one check for all its arrows. Where it waits with an
arrow of another read as well, of the judge's own or of another request,
that check shows the beads of every arrow, which is more than this pair.
So the request does not make it and makes no call for it, however often
it is asked: `check` says `pending` and `shared`. A queue worker makes it
in its turn, and keeps any wait the statement's check already had. It is
shown what followed the statement only if a read of the judge's own held
one of the arrows. A contradiction is one row for all the beads a
statement is said to contradict: a named pair that adds a bead to one a
read of the judge's own held leaves it that read's.

**What is decided again when the reply is stored.** That both beads are
live, that the scope of each is active, and that the worker still holds
the lease. If not, nothing of the reply is stored and the request says
`not_stored`; the receipt and what the call used are kept. Consent is
decided at each send, as for every model call: a reply to text that was
sent with consent is stored while the scope is active. A scope that takes
its consent back before the check has its check put off, and the arrow
stays held.

**What it leaves as it was.** Earlier verdicts, edges and receipts: a
read only adds rows. Every other bead's queued work. The bead's own read
against its window, if it is still owed one: a pair read does not count
as that. The engine holds no verdict of a user's own, so a host that
keeps one decides which it shows.

**The answer** is one line: the request, where its read stands (`refused`,
`not_read`, `reading`, `in_doubt`, `judged`, `not_stored`, `failed`),
whether that is final, why nothing was sent this time if nothing was, the
calls of its read and of the check that settled it with what each was
counted as and used, the verdicts given of the pair, where the check
stands, and the edges and name links those calls wrote. Verdicts and edges
are the records an export writes for them, under the same keys. A check
that was tried and settled nothing is not among the calls: it has a
receipt of its own, as every call has, and the run that made it names it
under `sent`. The command exits 0 once the pair is
judged, 75 when nothing was sent and the same command may do it later, 3
when the workspace or a bead is unknown, and 1 otherwise.

| Nothing was sent because | `problem` |
|---|---|
| No `[judge]` is configured (the command says so as an error, and prints no line) | `no_judge` |
| The request's name is not one | `bad_request_id` |
| Both IDs are one bead | `same_bead` |
| The workspace is not there | `unknown_workspace` |
| A bead is not one of this workspace | `unknown_bead` |
| A bead is a group, which holds no text | `not_source_content` |
| A bead was erased | `bead_erased` |
| The name was given to two other beads | `request_reused` |
| A judge is reading in the workspace | `judge_busy` |
| A bead's scope has not granted the destination | `no_consent` |
| A bead's scope is paused or revoked | `scope_not_active` |
| A bead is a tool call no model has read yet | `nothing_to_show` |
| The day's budget is spent | `over_budget` |
| The lease ran out before the call | `lease_lost` |

The reasons down to `judge_busy` are found before the request is written
down, and a request refused for one of them writes nothing. The rest are
found by the permit, after it: the request is kept, with no receipt, and
is decided afresh when it is asked again.

A nominated read's verdicts are rows of `verdicts` like any other, of a
first read, and its edges are rows of `edges`: an export gives them as
`verdict` and `edge` records under the read's call, and nothing a host
reads changes shape. Erasing either bead deletes the verdicts, as for any
pair, and leaves the nomination, which holds two IDs and a name. The
request then no longer says whether a check was owed (`erased`); an edge
that was written stays in the store.

## Records and export

`core_memory.record.v2` is the public JSON form of the engine's primitives:
`event`, `chunk`, `chunk_read`, `tool_outcome`, `verdict`, `bead`, `edge`,
`name_link`, `erasure` and `revision` records. `core-memory export` writes them as JSON
Lines, one workspace after another, each in `seq` order: an event with its
chunks, then what a model read in them or wrote about the tool call as it
was read, what a judge said as it was stored, and an erasure where an event
was erased. A read by a judge is exported as its verdicts first, one for
each pair, and then what they amounted to: the edges that end currency,
the other edges, the group beads with their edges, and the name links. A
`bead` record is a group bead a judge made; a bead of source content is its
chunk, or its tool call's event, under the same ID. An `edge` record names
its arrow and the arrow's type.

An erased event's own records, and what was read in it or judged of it, are
not exported. An edge is: it holds two IDs. So is a `revision`, which names
the event a source replaced and the event that replaced it, at the `seq` it
was recorded. Every record but a `chunk` carries its `seq`,
and `export --workspace W --after N` resumes after it. A chunk has a key of
its own and no place in the order of its own: its place is its event's,
whose record says how many chunks follow it (`chunk_count`). A
`record_key` names one record for good, so a record delivered twice is
kept once.

An export holds what was stored. What is owed, and what is true only now,
is not in it: the queue, an arrow that waits for its check, the beads a
judge's read showed, a receipt, a nomination, a scope's state and its
consent. Those are read in place, by a role that is granted them. So a
record can say that two beads were compared, and no export says that two
were not.

A judge reads across the scopes of a workspace, so what it says can join
beads of two scopes. `export --scope S` leaves such records out: it gives
only what lies wholly inside the scope, and does not say that another
exists. A record of what a judge said has no one scope of its own. A
`verdict` and a `name_link` record name the scope of each of their beads.

The tables are the truth; records are how they are published outside SQL.

## Recall

Recall answers one question: which stored text holds these words, or says
what this question asks, and what did a judge say of it? `core-memory
recall` asks it from the command line, and `POST /v1/recall` over HTTP. By
the words it makes no model call, so it works whether or not a reader, a
judge or an embedder is configured. With an embedder it makes one, to give
the query a vector; see [Finding the meaning](#finding-the-meaning).

### A query, not a store

Recall reads `chunk_text`, the one copy of source text, through a full-text
index on that table, and `edges`, which hold what a judge said as IDs. It
keeps nothing of its own: no copy of the text, no graph to keep in step
with the tables. The vectors it compares are rows of the same database,
deleted by the statement that deletes their text. An erase therefore
reaches everything recall could return, in the erase's own transaction, as
it reaches everything else.

A separate search engine or graph database would hold a second copy of what
sources said. Erasing would then be a job across systems that can half
fail, and the copy would have to be kept current with every admission. The
judged edges already are a graph, in the same database: following them is
an ordinary recursive query.

### Finding the words

The index holds each chunk's words as PostgreSQL's English text search
configuration reduces them, so `deadlines` finds `deadline` and common
words such as `the` are ignored. The configuration is part of the index;
changing it is a migration.

**Any word, by default.** A chunk matches if it holds any word of the
query, and the query is plain text: nothing in it is an operator. A caller
is usually an agent passing on a question, and a question's words are
almost never all in one chunk. Requiring them all returns nothing, and a
stray `or` in a sentence would change what is asked.

The matches are ranked by how rare their words are among them. A word's
weight is the natural logarithm of one plus the matching chunks over the
chunks that hold the word, and a chunk's rank is the sum over the words it
holds. So a word that every match holds counts for little, a word that one
match holds counts for much, and a chunk that holds every word has the
highest rank there is. Chunks of one rank come newest first.

Nothing is stored for this, and no chunk's text is read again to rank it.
The index is asked, word by word, which chunks hold it, and the counts are
made from the matches of the one query. Breaking text into words is the
cost of a text search, and the index already paid it: on 300,000 chunks,
ranking 100,000 matches from the index took 0.2 s where reading their text
again took 6.5 s. It is not BM25: how often a chunk holds a word, and how
long the chunk is, are not counted. Chunks are cut to similar lengths, and
a count that needs the text would cost what the index saves.

**Every word, when asked** (`match: all`). The query is then read as a web
search reads it: every word is required, `"quoted words"` must stand
together, `or` takes either of two words, and `-word` leaves out what holds
it. These matches are ranked by how closely and how often the words occur
in them (`ts_rank_cd`), which reads each match's text, then newest first.

**One search has its own time limit.** A search's cost grows with what is
stored: a very common word is held by many chunks, and each is counted.
One search of a recall may run for `store.search_timeout_ms`, 5 seconds
unless set and never more than a statement may. A search that runs past it
is ended and the recall is not: it runs inside a savepoint, the other
search still answers, and the answer says which was left out (`words` or
`meaning`: `unavailable`). A recall that failed instead would be asked for
again and run as long again. With nothing else searched, the answer is
`not_searched`, never `no_match`.

Only the first 100,000 characters of a chunk are indexed. A text search
vector holds at most 1 MB, and computing one for a longer text would fail
the admission that stores it. The chunkers' defaults cut text far shorter.

A bead is one match however many of its chunks hold the words: a tool call
is one bead, with the rank of its best chunk.

A query that holds no word to look for is answered `no_terms`, not
`no_match`: nothing was searched. That is a query of common words or
punctuation only and, where every word is asked for, one that names only
words to leave out or offers one as an alternative (`-draft`, `launch or
-draft`). The index cannot answer those, and PostgreSQL would read every
chunk to.

### Finding the meaning

Words find a chunk only if the chunk holds them. A question is often worded
otherwise than its answer: "what do we charge" is answered by "the
subscription fee goes up in March". An embedding model gives a text a
vector, a list of numbers, such that texts that mean alike get vectors that
point alike. With an `[embedder]` configured the engine has one give each
chunk a vector, and recall compares the query's vector with them.

**What a vector is, and is not.** A vector is an index of a chunk's text. It
finds chunks; the answer is always their stored text. It is never evidence
and never a relationship: no edge, verdict or type is written from a
distance, and a judge is not shown one. Two chunks being near says only
that a search for one may find the other.

**Embedding.** Admission queues each chunk of a message, a document or a
record for a vector (`embed` work); `core-memory read queue` queues what was
stored before. A tool call's chunks get none: a tool call's text is never
sent to a model whole. A call goes through [the four steps of a
call](#the-four-steps-of-a-call) as a read does, with the same consent,
budget and receipt: nothing is sent for a scope that has not allowed the
embedder's destination. The reply is checked: a vector for each chunk, all
of one length, of numbers, none all zeros. A call that fails is made again
by [the queue](#the-queue), after a wait, at most `max_attempts` times,
each attempt with a receipt of its own; the transport itself never retries.
A chunk longer than `max_input_bytes` is embedded by its start, and its
row says how many bytes that was, as the word index holds only a chunk's
first 100,000 characters.

A vector is stored once for a chunk and an embedder revision. The revision
is a hash of what decides a text's vector: provider, endpoint, model,
length asked for and the two prefixes. Changing any of them is another
embedder: its vectors are never compared with the old ones, the old rows
stay as every row does, and `core-memory read queue` queues every chunk for
the new one.

**Any provider.** The embedder speaks the OpenAI-compatible `/embeddings`
API, which hosted providers and local servers alike speak (Ollama, LM
Studio, text-embeddings-inference, vLLM, llama.cpp). A binding names the
endpoint, so a model on the same machine is a matter of configuration, and
its destination is `localhost` and its port: text leaves the engine and not
the machine. Core has no code for any one of them.

**Comparing needs pgvector.** Vectors are stored as `real[]`, which every
PostgreSQL has, so the schema needs no extension. Comparing them needs the
`vector` extension (pgvector). Recall asks the catalog where it is
installed and names its type and operator with that schema, as every
statement here names what it uses; it never relies on a search path.
Without the extension, or without `USAGE` on its schema, vectors are still
stored and recall answers from the words and says `not_installed`.

The search is exact: every vector of the scopes searched is compared, by
cosine distance. Its cost grows with what is stored. It is not an
approximate index, and nothing is tuned or rebuilt. A comparison that runs
past the time one search may take is left out as a search by the words is:
the words answer, and the answer says `unavailable`.

**How far it reached.** An answer that was searched by meaning says how
many vectors the query was compared with and how many beads of messages
and tool calls the scopes searched hold (`compared`). The first is the
smaller while text waits for its vector, where a scope does not allow the
embedder, and for every tool call, which is never given one. Without the
two numbers, a store that is half embedded would answer as if the whole of
it had been searched.

**The query.** A query is the caller's own text, not stored text. It is
sent to the embedder without a receipt, and it is never stored or logged.
It is sent only when a scope that would be searched holds vectors of the
current embedder and allows its destination now; otherwise it is sent
nowhere and the answer says `no_vectors`. Asked for the words only
(`"search": "words"`), it is sent nowhere. Only vectors of scopes that
allow the destination now are compared, so a scope that takes its consent
back is no longer searched by meaning, though its words still are.

A recall waits for its query's vector, so each try has a short timeout of
its own (`question_timeout_ms`), and no store connection is held while the
embedder answers. A try that fails in a way that may pass, because the
provider did not process the request or its reply did not come, is made
again, `question_attempts` times in all. A failure that would repeat is
not: a key the provider turns down, a provider that says when to come
back, a reply of the wrong shape. Then the answer is made from the words
alone and says `unavailable`. It never fails because the embedder did.

**Putting the two searches together.** Asked plainly, recall runs both
searches and merges their matches by reciprocal rank fusion: a bead's score
is the sum, over the searches that found it, of 1 / (60 + its place in that
search). Places are added, never the searches' own scores, which measure
different things. A bead both searches put among their first sixty
outranks one that either put first. Each search is read 2,000 matches deep
before the two are merged, whatever the answer holds, so the merged matches
have one order: the matches of an answer of ten are the first ten of an
answer of fifty, and a search gives that order however deep it reads. Read
only as deep as the answer needed, the order would change with what was
asked for, and a longer answer could leave out a match a shorter one held.
Each match says which search found it (`by`: `words`, `meaning` or
`both`) and, if by meaning, its cosine distance from the query. The answer
says whether meaning was searched (`meaning`), and if not, why not.
`"search": "meaning"` searches by meaning only; if that cannot be done the
answer is `not_searched`, never `no_match`.

By meaning something is always nearest, so a search by meaning returns the
nearest chunks however far they are. `max_distance` sets a limit for an
embedder whose distances are known; without it a caller reads each match's
distance. What follows a match is the same whichever search found it: what
is current, the arrows followed, the text returned.

**A host reads the vectors in place.** memoriesQL may read `chunk_vectors`
under grants and policies of its own, as it reads the other tables, and
page new rows by `seq`. Vectors are not exported: they are an index, and
can be made again from the text.

### What is current

A match that a `repl` or `withdraws` arrow points at is no longer current,
and neither is one whose source has sent a later version of its event. The
two are answered differently, because they are said on different
authority.

A match whose source replaced it is not returned unless the caller asks
for such matches, and the current end of its chain is returned in its
place, marked as the successor of the match. The source said the earlier
version is over, in the event's own fields, and no reading is involved.

A match a judge's arrow ended is returned where it ranks, marked
`current: false`, with the bead whose arrow ended it and that arrow
(`ended_by`, `ended_with`) when the caller may read that bead. The current
end of its chain follows it, marked as its successor.
[What a judge's arrow is worth](#what-a-judges-arrow-is-worth) says why.
A match that both hold of goes by its source: it gives its place away, and
asked for, it comes marked with both.

A chain never branches, so it has one end. A step of it is a judge's arrow
or a source's revision, and one chain may hold both. When that end was
erased, or is in a scope the caller may not read, nothing is returned for
it: what an erased statement replaced does not become current again.
Asked for with `include_ended`, a match its source replaced is returned
marked `current: false` and `revised: true`, with the bead that stands in
its place when the caller may read that bead.

### What a judge's arrow is worth

An arrow is a judge's reading of two statements, made when the later one
was stored. The judge has the two texts and what lay near them. It does
not have the question a caller will ask, and that can decide what the two
are to each other: two priorities pull apart only when the options in
front of someone force a choice between them, and a correction of one
part of a statement leaves the rest of it standing for every question
about the rest. A check by a second read lowers how often a reading is
wrong. It cannot give the judge the question.

So the engine acts on a source's statement and reports a judge's. In an
answer:

- an arrow adds: the bead it leads to, and the arrow;
- an arrow takes no match out, and gives no match's place to another:
  every match an answer would hold with no judge, it holds with one;
- what a judge ended says so, by which bead and with which arrow, and its
  text is there beside the text of what the judge said replaced it.

Whoever answers from recall has the question, and decides with it.
Through 2.9 a match a judge ended was left out of an answer unless the
caller asked for it. A caller then had only the later statement and the
judge's word, and a wrong ending could not be seen from the answer.

The engine's own bookkeeping still goes by the arrows as written, because
it has to settle on one account to stay consistent: `current` in an
answer and in `bead_state`, a chain's one end, which disputes are open,
and what a later judge is shown as no longer current. None of that
removes text from an answer.

A bead is `disputed` while a `!contradicts` arrow joins it to another bead
and both are current. A contradiction ends neither.

### What a source revised

A source can say that an event is a new version of another, in two ways:
it names the earlier one in `structure.revision_of`, or it sends an
editable record again with new content, which the engine admits as a
revision of that record. This is the source's own statement, in the
event's own fields. The engine acts on it without asking a model: the
earlier version is no longer current.

The field means a new version of a whole object, and nothing looser: an
event that adds to another, or answers it, names it with `reply_to` or
`parent`, which are shown to the judge and end nothing.

It is not a relationship, and no edge is written for it. A relationship is
what a judge says of two memories after reading both. A revision is what
one source says of its own object, and nothing is read from the text to
find one: a revision that is only said in words, "ignore my earlier note",
is still a judge's to read, with its check.

A judge is still shown the version a new event names, and is shown it as
no longer current, as a bead that an arrow ended is. So it replaces and
withdraws nothing there: a reply that tries is turned down as any reply
about a bead that is not current is, and no call is spent on a check of
what the source already said. What else it says of the two versions,
or of an earlier version and anything else, is written as any relationship
is. A dispute with a version that its source replaced is no longer open,
and is not shown to a judge first.

A judge alone could not retire a document's earlier version. It is shown
at most four beads of the event a new bead names, and one statement ends
at most two, so the later chunks of a long document stayed current for
good, each taking a place in an answer beside the version that replaced
it.

Which events a statement replaces:

- An event whose `revision_of` names a revision replaces that revision. One
  that names an object replaces every revision of it. The object is in the
  event's own scope, and in the `source_ns` the reference names or else
  the event's own.
- A version of an editable record replaces the versions of that record
  before it: its first version and the edits the engine named.
- Between two revisions of one object, where the statement does not say
  which is the newer, the later replaces the earlier: later by the time
  the events are ordered by (`time_at`), and then by arrival. That is
  every pair of versions of an editable record, and a revision that names
  its own object without naming a revision of it. So a change feed that
  delivers an older state of a record after a newer one does not put the
  older state in force, and a later revision that names nothing is not
  replaced by an earlier one that named the object.
- Two revisions of one object that the source numbered itself replace
  nothing by being stored. Its revision names are not an order the engine
  can read. The source says so with `revision_of`.

A statement holds whenever both events are stored, whichever arrived
first. It is acted on in the transaction that admits the second of them:
an event is replaced as it arrives by one already stored that names it,
and a late older version by the next version after it. The events of an
object may therefore arrive in any order, and the same ones end up
replaced. An event that names something never stored replaces nothing.

An event is replaced at most once, so the versions of an object are chains
that never branch: one that names a version already replaced replaces
nothing more, and stands beside the version in force. And never by an
event it replaced itself, directly or through others, so a chain never
closes into a ring: of events that name each other, the first stored
stays in force.

Each replacement is one row of `core_memory.revisions`: the later version,
the earlier one, and a `seq` of its own from the workspace's counter. The
row holds IDs only. It is never changed or deleted, and erasing either
event leaves it, so an earlier version does not become current again when
the version that replaced it is erased. An event that was erased says
nothing more: one that names it finds nothing to replace, and it replaces
nothing that arrives after it is gone. A wrong statement cannot be taken
back in place, as a wrong arrow cannot: the source sends the content again
as a new event.

Every bead of a replaced event is ended. The bead that stands in the place
of one of them, which an answer gives as `ended_by` and follows to the
chain's end, is the new version's chunk of the same number, or its first
bead where it has no such chunk. Where a judge's arrow also ends the bead,
the arrow is followed: it names the very statement.

What an admission reads for this is led by an index, so it does not grow
with what is stored: the events that name an object
(`events_revision_of_idx`), and the edits of a record in the order of
their time (`events_edits_idx`). A record edited fifty thousand times
admits its next edit in the time its second took. An event that names an
object whole reads every revision of that object, so a source that sends
very many revisions of one object does better to name the revision before.

Migration 6 records what the events already stored say, by the same rule.
The rows are numbered when it runs, each workspace's in one step from its
counter, so a reader that pages by `seq` meets them as new. On a store of
500,000 events of which 300,000 were versions of something it took 21
seconds; the engine answers `busy` while a migration runs.

### Places in an answer

A recall reads each search 2,000 matches deep, and fills the first `limit`
places from them. A match its source replaced takes no place unless the
caller asked for such matches. What now stands in its place takes it, and
where that is already in the answer, or is gone, the place goes to the
next match. So an object with many replaced versions takes one place and
not the whole answer: three hundred versions of one record that all match
better than anything else leave nine places of ten to other things.

A match a judge ended takes its own place, and the end of its chain
follows it and takes none. An answer of `limit` places may so hold up to
`limit` beads more, one for each match. A statement a judge read as
replaced several times over takes a place for each of its statements that
matches, as it would with no judge.

Asked for with `include_ended`, a match its source replaced takes a place
as any other, the matches are the first `limit`, and what stands in the
place of each follows it.

Each bead of a chain is read once in making an answer, however many
matches lead through it. A match on the oldest version of a record with
fifty thousand versions is still fifty thousand steps to the version in
force, which took under a second.

Whether a bead is current, and whether it is disputed, is said whatever
scope the bead that ended or disputes it belongs to: an answer that left
it out would present a statement as current when the judge said it is not.
That other bead, its ID and the arrow, `ended_with` included, are shown
only to a caller that may recall from its scope.

### Following arrows

From the matches and their successors, recall follows the judge's arrows,
in either direction, up to `follow` steps: 1 unless asked, at most 2. It
returns the beads it reaches, nearest first and, at one distance, newest
first, at most 100 of them, and says how many more there were. Each comes
marked current or not. Then it returns every arrow between two beads of the
answer.

- A group a judge made holds no text and costs no step: the members of a
  match's group are one step from it.
- A negative arrow (`!confuse`, `!contradicts`) is followed to the bead on
  its other side and no further. Nearness is not completed through it.
- A bead in a scope the caller may not read is neither returned nor passed
  through, and no arrow to it is shown.
- A match left out because its source replaced it is not brought back
  this way, and nothing is reached through it. A match a judge ended is in
  the answer, and arrows are followed from it as from any match.

### What an answer holds

Each bead comes with its kind, its event's ID and key, who the source said
produced the event, its time, how it came into the answer (`match`,
`successor` or `linked`), for a match which search found it and how near
it is, whether it is current and disputed, what ended it and whether a
judge's arrow or its source did, what waits for its check (`proposed`: an
ending or a dispute a first read gave and no check has confirmed, with the
later bead it came from), the type the latest read of its chunk gave, and
its text verbatim, chunk by chunk: one chunk for a
message's bead, every chunk of a tool call. Nothing a model wrote stands in
for the text. An answer carries
at most 1 MiB of text, given to the beads in the answer's order; a bead
whose text would take it past that comes without it, marked
`text_omitted`. At most 50 matches are returned, 10 unless asked.

### The form an answer is sent in

`Engine::recall` gives an answer whole, and what is sent is made from it
afterwards by two pure functions of the core (`answer.rs`), the same for
the command, the HTTP service and a program that links the engine. One
writes the answer, as JSON or as text. The other cuts it to a number of
characters.

JSON is a program's form: about 600 characters go with each statement for
IDs, keys and digests. A model reading the answer has no use for most of
them, and they are what it pays for: on a store of short messages they were
about four fifths of the answer. The text form holds the same statements word for
word, numbered, with who said each and when, what ended or disputes it or
waits to, and the arrows between them in the directory's words. It adds
nothing the answer does not say, and it keeps apart what a source said
(`its source replaced it with`) and what a judge read (`read as replaced
by`). A statement's text is data from outside, so every line of it is set
in by two spaces, no line the engine writes is, and a character that would
act on a terminal is spelled out: no text can pass for a line of the
answer.

The cap exists because length decides whether an answer is read at all. A
harness that runs a command for an agent keeps back an output past its own
limit and shows the start of it, so a long answer reaches the agent as a
few statements cut anywhere, with no word of the rest. Whole beads are left
out instead, and the answer counts them (`left_out`). Room goes to the
beads in the answer's order, and one that does not fit is passed over for
those after it that do. Text is capped at 20,000 characters unless the request says
otherwise; JSON is not capped unless it does, so a program reads what it
always read. The cap counts what is sent, so the same cap holds more
statements as text.

The cut is made after the read and not in it. The store does not know the
form, the read is one snapshot of at most 1 MiB of text either way, and a
search does not become another search because its answer is shorter.

The event's `actor` is the one the source declared, unchanged: its ID, its
kind and, where given, its role. It says whose words the text is, so a
caller can tell a user's statement from an assistant's reply without
reading either. An event whose source named no one has no `actor`; nothing
is read from the text to supply one. It is part of what the source
declared about the event, kept with it and erased with it.

The answer, and the query, may hold what sources said. Neither is logged,
and a refused request is answered without repeating it.

### The search alone

A recall answers a question, and is sized for one: at most 50 matches,
with text. A caller that reads the store itself, and puts a question as a
query over it, wants the search without the rest. On a real store a
question matched between a fifth and two thirds of all chunks, so 50
matches are a small window, and an answer that is a list, a count or a
span of time needs the matches as rows to filter and count, not as text to
read.

`core-memory search` and `POST /v1/search` make the search a recall makes
and answer with IDs: each match's bead, its rank and which search found
it, best first, up to 2,000 of them, and how many beads matched in all. It
runs on a recall's terms throughout: the same words and ranking, the same
order of matches at any depth, the same use of the embedder, the same
scopes for the same token, the same time limit for each search. It follows
no arrows and reads no text. A match that is no longer current is returned
as any other, where a recall would answer with what replaced it: the
caller reads `bead_state` and `revised_beads` for that.

A search may be confined to chunks the caller names, up to 2,000 of them.
A host that lets a reader see part of a scope has no other way to have that
part searched: its own query cannot use the index, and a search of the
whole scope would rank and count what the reader may not see, then cut the
answer before the host could take those out. So the confinement comes
first. Which chunks match, each word's weight, the count of matches and the
cut are all made from the chunks named, and so is the comparison of
vectors: the answer is the one a store holding only those chunks would
give, and it says nothing of any other. The chunks narrow the scopes a
token may search and never add to them, and one that is outside them,
erased or unknown is passed over without a word, so the answer does not say
which IDs exist. They are chunk IDs because that is what is searched, and
because a reader may be let see one chunk of a tool call and not the rest.

Confined, the words are not looked up in the index, which would say which
of all the chunks hold each word. Each chunk named is broken into its words
once instead, so the cost follows the chunks named and not the store or the
number of words asked for. A chunk holds a word in the one reading exactly
when it does in the other.

A recall or a search may also be kept to what some sources sent, or to
everything but what some sent. A source is named by the `source_ns` of its
events, whole and as written; a request names up to 32, in one list or the
other and never both. A store often holds sources of different standing
side by side: the notes an assistant chose to keep, beside the sessions
they were written in. A caller that wants the notes has to have them
searched alone, for the reason a reader of part of a scope does: a search
of everything ranks and counts the sessions too, and cuts the answer
before the notes could be picked out of it. So this confinement also comes
first. What matches, each word's weight, the count, the cut and the
comparison of vectors are made from what the sources named sent, and
nothing of another source is matched, weighed or counted. With chunks
named too, a chunk is searched when both allow it. A name that no event
carries finds nothing and is not said to be unknown.

It confines the search and nothing after it. What became of a statement is
a fact about the store and not about a source: a note that a judge read a
later message as replacing comes with the message after it, a version its
source replaced gives way to the version in force, and an arrow is
followed from a match to what any source sent. An answer kept to one
source's own statements would return the note without what was said of it
since, and that would be the engine saying less than it knows.

An event's source is a column of `events`, so this needs no table, index or
migration: each chunk considered is taken to its event by the two primary
keys. The words are still looked up in the index of the whole store, so
the cost follows what holds the words there and not how much the sources
named sent: a search kept to a small source costs about what the search of
everything does, and one that keeps most of a store costs up to about
twice that, where measured on 100,000 chunks. A column of the source on
the chunk's own row would take the lookup away. That is a migration, and
it waits for a store on which the lookup is what a search waits for. An
erased event keeps no source name, and is searched by nothing.

It is the engine process that searches, not a function in the database.
The search by meaning needs the query's vector, which only the engine can
ask its embedder for. The search by the words needs the index, and
PostgreSQL will not use an index for a text match under a row policy that
filters rows, because it cannot trust the match to keep hidden rows hidden.
The engine's role reads every row and applies the scopes itself, so its
search uses the index; a reader's own query would read every chunk it may
read.

### A query of the caller's own

`core-memory select` and `POST /v1/select` run one `SELECT` that the caller
wrote. Agents write SQL well and ask for it: a list, a count, a span of
time or a walk along links is one query, where it takes many recalls or
cannot be asked by one at all. The search alone does not give them that. It
answers with IDs for a caller that has a database login of its own, with
grants and policies someone set up, and an agent has none.

**The query is read and written again.** Running a stranger's SQL safely is
usually left to the database: a role that may read three views and nothing
else. That needs a second login on every install, a password for it, and
views with the caller's scopes in them, and it still lets the query call
any function the server has. So what the caller wrote is never sent.
`core-memory-core::admit` parses it and writes a query of its own that says
the same, from closed lists: names in quotation marks, the functions and
types it knows with their schema before them, numbers as their digits, and
every quoted value as a parameter. A part it does not know is refused. What
runs holds nothing the module could not have written, whatever the parser
made of the text and whatever PostgreSQL would have.

- A name in `FROM` is one of three tables or a `WITH` of the query's own.
  Each is written as a name with a space in it that only the query defines,
  so no table of the store, and no catalog, can be named.
- `s.f` is also `f(s)` to PostgreSQL, for any function that takes a row. A
  name of the caller's that no table has is therefore written with a mark
  before it, a control character, which no query may hold and no function's
  name has. It is taken out of the answer and of what the database says.
- The parser's structures are taken apart field by field, so a clause a
  later version of it adds breaks the build and is not passed over.
- A query is read on a stack of its own, and its length, its words, its
  levels and its columns are bounded.

The engine's own login runs it, inside the read-only transaction every read
has, under the time one search may take. No migration and no grant is
needed, and a host's roles are not touched.

**The tables are views over what recall reads.** `statements` has the
messages and tool calls of the scopes the caller may recall from, with what
the source declared (who, when, where), the type a reader gave and what
became of each, by recall's rules: a judge's arrow or a source's later
version, and disputes that are still open. What ended a statement in a
scope the caller may not read is not named: the statement is `ended`, and
no more is said. `links` has the judge's arrows from both ends, in the
directory's words, with no group in it: the members of a group are linked
to each other, since a group holds nothing to read. They are defined in the
query and not in the schema, so they may gain a column without a migration.
An arrow that waits for its check is in neither. Recall gives it marked as
proposed, and a table has nowhere to say so that a query would not skip.

**A search is a table, made first.** `memory_search('words')` is taken out
of the query, made as `/v1/search` makes one, and handed back as rows. It
could not run inside: the index cannot be used under the filter, and only
the engine can ask an embedder for a vector, which it does with no
transaction open. That is why its words are written in the query and are
not a column's. What each search came to is in the answer, because a query
over one that found nothing, or could not look, gives the same no rows.

**What a refusal may say.** An agent mends a query from the message, so a
refusal names the part at fault and what to write instead, and where the
database refused it, passes on the database's words. They may hold what the
caller wrote and never what is stored: a value the database could not read
is taken out unless the caller wrote it, and text a source sent may not be
cast to a number or a time at all, because PostgreSQL would write the first
one that is neither into its own log. The refusal goes to its caller. The
engine logs none of it, nor the query, nor a row.

### A question of statements

A search finds statements by their words or their nearness in meaning, and
SQL counts and joins them by what is recorded of them. Neither can say
which of forty messages about a supplier give a reason for dropping it. A
model that reads each of them can. So a query may hold
`sem_match(statement_id, 'question')`: true, false or null. And it may hold
`sem_extract(statement_id, 'question')`: the words of the statement that
answer, or null. Both are off unless the config has a `[matcher]`, which
names a binding.

**It is asked of what the rest of the query leaves.** A question cannot run
inside the database, and asking it of every statement would cost what the
store holds. So the engine takes it out. The `WHERE` it stands in is cut at
its `AND`s; the parts that ask nothing, and the questions before this one,
become a query of their own that finds the statements this one is for. A
question in a select list is for the statements of every row the whole
`WHERE` leaves, before any grouping, sorting or `LIMIT`. The model reads
those, and the answers go back into the caller's query as a table of ID and
answer. That is why a question may stand only in the `WHERE` or the select
list of a `SELECT` that can be run by itself (the query, a `WITH`, a table
in `FROM`, an arm of a `UNION`), and not in an `ON`, a `GROUP BY`, a
`HAVING`, an `ORDER BY`, or a query that leans on the row outside it. In a
select list it takes a column and nothing worked out from one, which could
come to another ID once rows are grouped. Both queries are the engine's
own, written from the same closed lists; the question is a value in
neither. The database reads the whole query before the first question is
asked, so that one it would refuse sends no text.

**Words are the statement's own.** What a model gives for `sem_extract` is
looked for in the text it was shown, as a reader's quotes are: exactly, and
if it is not there, with spaces and typographic marks read as their plain
forms. Where it is found, its place is kept; the value in the caller's row
is cut from the stored text there, by the database, in the snapshot the
query runs on. What is not found is no answer. It is counted as unread and
can be asked again, and is not taken for the statement's having none. So a
model can point at the wrong words and cannot put any in a source's mouth.
A tool call is not asked for words: a model is shown what another model
wrote of it, and a quote of that would be nobody's. The words are what a
source sent, so the rule that such text is cast to no number and no time
holds for them, and for a column a query makes of them under another name.

**Whether comes before which.** A model asked only for words gives some of
nearly every statement that holds a thing of the right kind: any day for a
deadline, "him" for a name. So for `sem_extract` it first says what an
answer has to be, and then of each statement whether it gives one, before
it gives any words. A no is no words, whatever stands beside it; a yes
without words is no reading, and is counted as unread. A provider that has
a reply's fields written in the order of the schema is
[given them in this order](#the-order-of-a-reply). What the model says an
answer has to be repeats the question, so the engine reads past it and
keeps none of it.

**A part would look like the whole.** A question that would be asked of
more statements than `max_statements` (200) is refused with their number,
before anything is sent. Reading the first 200 would give an answer that
looks complete and is not. For the same reason a statement with no answer
is null and not false, `matches` and `extracts` in the answer count each
kind by why, and
a query where not one statement could be read is refused with the reason: no
rows would say that nothing matches.

**It is a model call like the others.** `Store::permit_match` does for a
batch what a judge's permit does: under the workspace's lock it leaves out
every statement whose scope is not active or has not granted the
destination, checks the day's budget and commits the receipt, and only then
gives the text. A tool call is shown as what a model wrote about it. No
connection and no lock is held while the model answers. Two things differ,
because a caller is waiting. Nothing is queued, and nothing is tried again:
a call that fails leaves its statements unread, and asking again asks only
about those. The HTTP service asks for a bounded number of requests at
once, because each holds a thread while the model answers and events are
admitted on threads of the same pool. And where no call of those made at once got through, the rest
are not made. One statement a model declines does not cost the others their
answers: its batch is cut in two until it stands alone, a bounded number of
times.

**A caller decides what it costs.** Every other model call follows from
what an operator configured and what a source sent. Here whoever may recall
may ask, as often as they like. So a matcher's binding must have a
`budget`, and the engine refuses a config where it has none.

**An answer is kept, and is nothing but an answer.** The next page of a
query, or the same count next week, would otherwise pay again and might get
other rows. `match_reads` keeps the word a model gave, or the place of the
words it pointed out, under the statement, a keyed hash of the question and
the revision of the binding, which covers the model and the instructions.
Another model or another wording has not been asked, and neither has the
same question of the other kind. Two callers that ask at once are both given the first answer
stored, so that the next page of either agrees with this one. An answer is
given again only to a caller that may recall from the statement's scope,
whatever consent the scope has since taken back: nothing is sent for it.
Nothing else reads the table. A matcher sees one statement and one
question at a time, so it can say nothing of how two relate, and what it
says is never a type, a verdict or a standing.

`POST /v1/match` asks a question of statements the caller names, for a host
that finds them itself. It answers for every one of them, in the order they
were named, and refuses only a request that is at fault or an engine with
no matcher: there the caller sees which were read.

### Standing alone

Recall, search, select and the views are the engine's own, under its own
names, tokens and grants. They work the same whether the engine runs by
itself, beside an application, or inside a host's database, and a host's
needs are met by surfaces anyone running the engine can use. A search
answer's IDs join to the views in one query of plain SQL, with no host in
between. What a host adds is its own: who may read what, a language for
questions, and interpretation over long ranges.

### Who may recall

The command runs with the store's own login and may name any scope. Over
HTTP, each token lists the scopes it may write (`scopes`) and, separately,
the scopes it may recall from (`recall`). A token has no `recall` unless it
is given one: what writes into the engine does not read it back. A request
that names a scope its token may not recall from is refused without saying
whether the scope exists.

Recall reads what is stored, whatever its scope's state: pausing or
revoking a scope stops capture and model calls, not reading. Erasing is
what takes text away.

### One snapshot

Every statement of a recall runs in one read-only transaction on one
snapshot, which takes `schema_migrations` first, as every read of several
statements does (see [Upgrading](#upgrading)). A query's vector is asked
for before that transaction starts, after one statement that says whether
there is anything to compare it with.

## Crates

```
core-memory-contract -> core-memory-chunker -> core-memory-core
    -> core-memory-store-postgres / core-memory-source-* / core-memory-model-*
    -> core-memory-sidecar, core-memory (facade)
```

`core-memory-core` holds the pipeline and the `Store` trait and imports no
database or provider crate. `scripts/check_layering.py` enforces this.

## Testing

Unit tests need nothing. Tests that touch the store run against a real
PostgreSQL server behind the `postgres-tests` feature:

```bash
CORE_MEMORY_TEST_DATABASE_URL=postgresql://postgres:secret@127.0.0.1:5432/postgres \
    cargo test --workspace --all-features
```

Each test gets its own database, cloned from a migrated template. There is
no in-memory store: the engine's guarantees are transactional, so they are
tested where they hold.

The tests of recall by meaning install the `vector` extension in their own
database, so they need a server that has it, such as the
`pgvector/pgvector` images CI uses. On a server without it they say so and
pass without searching; with `CORE_MEMORY_TEST_PGVECTOR=required`, as in
CI, they fail there instead. The embedder in tests is a stand-in.

Two checked-in files pin what others depend on. A difference in either
fails a test, and is read before it is accepted:

- `tests/golden/export.jsonl` in the store crate: the records exported for
  a fixed set of events, with every ID, hash, range and judgment.
- `tests/golden/schema.txt` beside it: what a host sees of the
  `core_memory` schema. Every table and column, what each role may do with
  it, its row security, triggers and indexes, and every function with who
  may call it.
