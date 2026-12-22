# CLAUDE.md — Core Memory 2.0 (Rust engine)

The Python 1.x implementation lives on the `v1.x` branch. This tree is the
Rust rewrite. Do not port 1.x code here; port ideas only when the engine's
scope below calls for them.

`docs/architecture.md` holds the design behind the invariants in this file.
Sections it marks *planned* are designed and not built yet.

---

## What this repo is

The Core Memory engine turns any stream of source events into durable,
auditable memory in PostgreSQL. For each SourceEvent it:

1. admits the event with its exact bytes and a stable identity;
2. cuts it into deterministic chunks and attaches deterministic facets;
3. commits the event, its chunks, their text and its beads in one
   transaction;
4. asks a model for each chunk's type and where its entities, actions and
   outcomes are, when a reader is configured and the chunk's scope allows
   the model's destination;
5. shortens each tool call by fixed rules and asks a model what the call
   did and what came of it, when a tool reader is configured and the call's
   scope allows the model's destination;
6. asks a judge model how each new bead relates to the beads nearest it
   in time, across the scopes of its workspace, and to those of the events its
   source names, when a judge is configured and each bead's scope allows
   the model's destination; and, on the same terms, how two beads relate
   that an operator names;
7. asks an embedding model for a vector of each chunk that is not a tool
   call's, when an embedder is configured and the chunk's scope allows the
   model's destination.

It also keeps what a source says of its own events. An event that names
another as what it revises, or an edit of an editable record, ends the
earlier version as it is admitted. No model is asked.

It also answers recall: the stored text that holds words of a query,
verbatim, with what a judge said of it. Any word matches unless every word
is asked for, and rarer words count for more. Recall is a read of the same
tables and keeps nothing of its own. With an embedder it also finds text by
meaning: the query is given a vector and compared with the chunks' vectors,
and the answer says which search found each match. A vector finds a chunk.
It is never evidence, and what is returned is always the chunk's stored
text. A search is a recall's search alone, read up to 2,000 matches deep
and answered with IDs, for a caller that reads the store itself. It may be
confined to chunks the caller names, and is then the search of those
chunks alone: nothing outside them is matched, weighed or counted. A recall
or a search may be kept to the sources a caller names, or to all but
those, on the same terms. That confines what is searched and nothing
after it: what a judge said replaced a match follows it, the version a
source replaced a match with stands in for it, and arrows are followed,
whichever source sent them.

A recall's answer is sent as JSON, for a program, or as text, for a model
or a person. Both are written from the whole answer by the core
(`answer.rs`), and a request may cap either at a number of characters.
Whole beads are then left out, never part of one, and the answer counts
them. Without a cap JSON is whole and text takes at most 20,000. Text says
nothing the answer does not, and no line of a statement's text can pass for
a line the engine wrote.

A caller may also ask in SQL: `select` runs one `SELECT` of the caller's
own over three tables, the statements, a judge's links and what a search
finds, in the scopes it may recall from. It changes nothing that is stored.
It asks no model but the embedder of its searches and, where the caller
writes a question and an operator has configured a matcher, a model that
reads the statements the query comes down to. `sem_match(statement_id,
'question')` has it say yes, no or unsure of each, and
`sem_extract(statement_id, 'question')` point out the words of each that
answer. Words are the statement's or they are none: what a model gives is
looked for in the text, and only its place is kept. A host may ask a
yes-or-no question of statements it names (`/v1/match`).

PostgreSQL is the only store and the system of record. The engine owns the
`core_memory` schema. A host such as memoriesQL runs the engine against its
own database, governs it through SQL functions, and reads its tables.
Interpretation that evolves over long ranges happens in the host and reaches
the store through the engine as new rows. Nothing rewrites source.

memoriesQL is the priority host. No change here may break what it reads or
calls. It is not the only way to use the engine: every surface (the
command, the HTTP service, the read views) works with no host at all,
under the engine's own names, tokens and grants. What a host needs is
built so that anyone running the engine alone can use it too, and no
surface needs a host to be there.

The contract's shapes were chosen to match memoriesQL's, so that it maps
to them without translating: an event's fields, the source types, the
entity kinds, the patterns for names and attribute keys, the precisions of
a source's time and the format of a content hash. Comments in
`core-memory-contract` and `core-memory-core` say where.

---

## Guiding principles

- **The full chunk text is the memory.** No summaries, gists, rewrites or
  framing text ever stand in for it. Naive retrieval over raw text matches or
  beats transformed memory stores.
- **Boring primitives, rich views.** Events, chunks, facets, beads, type
  decisions and relationships are the primitives. Worldlines, tensions,
  storylines and similar ideas are views computed downstream, not storage
  concepts here.
- **The flat-file test.** Before building a feature, ask whether Markdown,
  metadata, embeddings and a periodic summarizer would do. Build it here only
  when that version fails a contested, temporal, distributed or
  action-relevant question.
- **Honest outcomes.** Every stage reports a typed outcome. `pending`
  (retryable) is never conflated with `unassigned` (a final judgment),
  `unsure` never counts as a no, and the engine never fabricates data to
  satisfy a consumer. Input that could be read two ways is refused, not
  interpreted. A failure that would repeat is never reported as one worth
  retrying: a command told to wait for a database that refuses its login
  would wait for good. A caller whose own request is not at fault is still
  told to keep its event and offer it again.

---

## Invariants — never violate these

### 1. Crate layering

```
core-memory-contract -> core-memory-chunker -> core-memory-core
    -> core-memory-store-* / core-memory-source-* / core-memory-model-*
    -> core-memory-sidecar, core-memory (facade)
```

- `core-memory-contract` depends on no other crate in this workspace.
- `core-memory-chunker` may depend only on `core-memory-contract`.
- `core-memory-core` imports no store, source or model-provider crate, and
  no database, network or async-runtime crate.
  `scripts/check_layering.py` enforces this in CI.
- Core has no code path specific to one host or one model provider.

### 2. Identity

- `event_key = (scope, source_ns, external_id, revision)`. Never positional,
  never derived from ingest order.
- The identity check compares the event-level hash before chunking, so a
  chunker change never looks like an identity conflict.
- Event and chunk IDs derive from the event key (and, for chunks, the chunker
  ID and revision and the byte range) with HMAC-SHA-256 under the workspace's
  secret key. Never from a global index.
- A scope belongs to one workspace for good, because its IDs are keyed by it.
- An erased event's ID is its tombstone. It is never reused or evicted, and
  no hash of the erased event is kept.

### 3. Determinism

- Chunk boundaries, chunk IDs and facets are pure functions of their inputs
  and versioned configuration. Changing behavior means bumping a revision.
- The clock, ID source, model transport and store are injected, never global.
- Chunks partition the source text exactly: concatenated in order they
  reproduce it byte for byte.

### 4. Relationships are judged, never inferred

A relationship is never created from similarity, chronology or shared keys
alone. Code computes what a judge is shown, by time and by what a source
names, and writes what the judge said. It never proposes an edge and never
picks a pair; a score is never evidence. Structural links (reply-to,
parent, revision-of) are facets and candidate seeds, not relationships: the
beads of an event a source names are shown however far apart in time they
are, and the judge decides how they relate. An operator may name two beads
for the judge to read together (`nominations`). The pair is the
operator's, never the engine's: no code here finds, ranks or proposes one.

- A relationship is an arrow of Mark Burgess's Semantic Spacetime, from the
  fixed directory `core_memory.arrows`, and of one of his four types:
  `near`, `leadsto`, `contains`, `express`. Changing the directory is a
  migration and a new rubric revision.
- Every pair a judge was shown gets a verdict, whatever it said: a row
  for each arrow it gave the two, or one that says `none` or `unsure`.
  `unsure`, and a pair that was never shown, are never a no.
- Two memories take every arrow that holds between them. What cannot be
  said together is refused: an arrow and `unsure`, one arrow both ways,
  `!confuse` beside another arrow, and `!contradicts` beside one that
  replaces or withdraws.
- An edge has no state and no weight, and is never changed or deleted.
- A bead is current while no `repl` or `withdraws` edge points at it and
  its source has sent no later version of its event. Nothing else ends it:
  a contradiction keeps both statements current.
- What a judge said is a reading, made without the question a caller
  asks, and recall gives it beside the text and never instead of it. A
  match a judge's arrow ended is returned where it ranks, marked with the
  bead and the arrow that ended it, and the end of its chain follows it.
  No arrow takes a match out of an answer or gives its place to another:
  every match an answer would hold with no judge, it holds with one. Only
  a source's own revision takes a match out.
- A source's revision is not a relationship. When an event names another
  as what it revises, or is a version of an editable record, the source
  has said the earlier version is replaced, and the engine acts on that:
  one row of `revisions`, two IDs, for two live events of one scope. No
  model is asked, nothing is read from the text, and no edge is written. A
  revision said only in words is a judge's to read.
- A judge is shown a version its source replaced as no longer current, so
  it ends nothing there and no check is spent on it.
- A source's statement holds whichever of its two events arrived first.
  The row is written in the transaction that admits the second, so the
  events of an object may arrive in any order and the same ones end up
  replaced. Where the statement does not say which of two versions of one
  object is the newer, the later by `time_at`, then by arrival, replaces
  the earlier: an older version that arrives late never ends a newer one.
- An event is replaced at most once, and never by an event it replaced
  itself, through any number of others. What an admission reads to find
  what it replaces is led by an index and does not grow with the store.
- A chain never branches. A bead is replaced or withdrawn at most once, a
  statement ends at most two beads and with one arrow, and only a bead that
  no arrow has ended ends another or is ended by one. The tables refuse
  anything else, whoever writes it.
- An arrow that changes what a reader takes as current is written only
  after a check, made without the first read, gives it again. So is a
  contradiction: it is shown to every later read while it is open, and an
  edge is never deleted. A check shows the bead the arrows run from, the
  beads they are about, what the first read showed between them in time,
  and a bounded number of beads that followed. Those that followed are
  shown only for an arrow a read of the judge's own held: the permit
  decides it, not the caller. Each bead is settled on its
  own, by what both reads support: none
  is ended that two reads did not end, and none is put in dispute that two
  reads did not find at odds. The setting `second_read` turns this off;
  nothing else does. For a pair an operator named it is never off: the two
  were read without what lay between them.
- A check settles only what it was asked. An arrow held while its
  statement's check is under way makes the check owed again, and the one
  in flight settles nothing.
- A check is not made when its arrow is held. It waits, a setting says
  how long, so that it can be shown what was said meanwhile, and a
  maintenance pass may ask for it sooner, though never sooner than a
  failed or refused call allows. A statement's one check waits for the
  newest of its arrows. Until then nothing is ended, and
  the held verdict is what says a change is proposed. The engine makes its
  checks without a host. Naming a pair asks for its check at once, as a
  maintenance pass may: its statement was stored before it was named. A
  longer wait that statement's check already has is kept.
- A pair an operator named is its two beads in every call made for it:
  the read, the repair of its reply, and the check, whoever makes the
  check and however long after. Code adds nothing to a pair it did not
  pick. A request makes the check only of what its own read held. Where
  the statement waits with an arrow of another read as well, its one
  check shows the beads of them all, and that check is the queue's to
  make: the request makes no call for it.
- Recall never gives a held arrow as a written one. The bead it would end
  or dispute is current and not disputed on that account, and lists the
  arrow and the later bead as `proposed`; the answer's arrows are written
  edges only. A caller is told of a proposed change only by beads in
  scopes it may read.
- A judge is told to end a bead only with a statement the bead can no
  longer be true beside, and one that speaks of the very thing it states
  and says what became of it. It is not to reason an ending out from what
  a later statement takes for granted: then the two are related or put in
  dispute, and both stay current. News of progress, in either direction,
  ends nothing, and where careful readers could disagree whether an
  earlier statement is over, it stands. This is the rubric's rule for a
  judge. No code checks it, and a source's own revision ends the earlier
  version whatever the two say.
- A check is asked a question of its own and has to answer it: of every
  bead shown beside the new one, whether it still stands. A reply that
  leaves one out is rejected. A read that is asked what a bead is related
  to may leave a relationship out, and leaving one out is never taken as
  saying it is not there. A check is not told what the first read said,
  nor which bead an arrow is held for.
- A check's verdict answers the check's question. `none` at a second read
  says the bead stands, not that the two are unrelated.
- A window is the beads nearest in time, up to a number of them, however
  long ago they were. A limit in time is a setting and off by default.
  What the store reads to find a window is bounded and does not grow with
  the store.
- A window keeps its start: where the new beads are the latest, it opens
  where the judge's read before it opened, and holds up to a third more
  than that number to do so, or else starts again. It leaves out nothing a
  window of that number would show, and never passes its limit in bytes.
  Only its length is chosen this way: which beads are near is still time's
  to say.
- A judge may be told types of the vocabulary to pass over
  (`pass_over_types`). A chunk's bead whose latest read gave one of them is
  not read as a new bead: the judge is not asked what it relates to among
  the beads before it. Nothing else changes. It is shown beside the beads
  read after it as any stored bead is, those of the read that passes it
  over among them, and takes verdicts with them; it is stored, searched
  and recalled as ever. The pairs that were never shown are never a no. A
  bead that a later one was read before is not passed over: its own read
  is the only one that shows the two together. Only a type a reader gave
  passes a bead over: a chunk with no type, one whose latest read
  abstained, and a tool call are read. A repair, a check and the read of
  a pair an operator named pass nothing over. The list is empty unless a
  config fills it. No code here decides a type or has one of its own to
  pass over.
- A group is one memory, and `same-memory` joins: beads joined by it,
  directly or through one another, are one group, with the group any of
  them already belongs to. Two groups already recorded are never made one.
- One memory is one telling. A reply may not give `same-memory` to two
  beads written more than a day apart, nor join two such through others,
  unless they are chunks of one event: what is said of a matter another
  day is another memory, with an arrow to the first. A bead joins a
  recorded group only within a day of every member of it the read was
  shown, so the same statements come out the same whether one read took
  them or several. Two beads one group already holds are let be.
- A bead a judge makes holds no text: it is a group, and IDs.
- What a matcher answers is not a relationship and not a fact about a
  statement. It is one reader's yes, no or unsure to one caller's question,
  and it picks that caller's rows. No type, verdict, edge or standing is
  taken from it, no judge is shown it, and recall does not read it. A
  statement that was not read is counted with why it was not. It is never a
  no, and a query where not one was read is refused, not answered with no
  rows.

### 5. One store, one transaction

- Admission commits the event, its chunks, their text, its beads and the
  reader's checkpoint in one transaction, and only while the scope is active
  inside that transaction. There is no second copy and no delivery step.
- Stored rows are immutable. Only erasing changes them.
- Only the engine writes the `core_memory` data tables. Hosts govern through
  the SQL functions and read through grants and policies of their own, on
  the tables or on the read views (`bead_state`, `bead_text`, `links`,
  `revised_beads`, `call_outcomes`), which run with the reader's rights. Row security stays
  on for every table and nothing is granted to `PUBLIC`.
- A read view a host already reads keeps the tables it reads. A rule that
  needs a new table is given a new view, so a host's grants still hold and
  its answers do not change under it.
- The engine's database role can read and insert. It cannot change or delete
  what it stored, a vector included, change a scope's state, give model
  consent, say what became of a call, or erase. The queue of its own work (`work`) is the one table it
  changes in place, and an arrow that waits for its check
  (`pending_chains`) is the one other row it deletes.

### 6. Text lives in one place

- Source text is stored once, in `chunk_text`. Every other table holds IDs,
  ranges, enums and engine-side times, with one exception: `tool_outcomes`
  holds what a model wrote about a tool call, an action of at most 120
  characters and an outcome of at most 200. It is erased with the call.
- Erasing a message removes its text and everything derived from that text,
  in one transaction. A new table that holds content must be erased with its
  source, and must say so in `docs/architecture.md`.
- A chunk's vector (`chunk_vectors`) is derived from its text, and text can
  be guessed back from it. A vector exists only while its text does: its key
  to `chunk_text` deletes it in the statement that deletes the text. That
  is the one key in the schema that deletes, and nothing else deletes a
  vector. The planner keeps no sample of one.
- What code computed from two beads' content for a verdict
  (`verdicts.columns`), and where a name stands in a chunk (`name_links`),
  are derived from text: both go when either bead is erased. Edges stay,
  as IDs, so what an erased statement replaced or withdrew does not become
  current again. So does a row of `revisions`, for the same reason.
- What a matcher answered of a bead (`match_reads`) was read in its text,
  so it goes when the bead is erased, in the statement that marks it. Its
  row holds what kind of answer it was, where in the text the words of one
  stand, and a hash of the question under the workspace's key. The words
  are not in it. The question itself is stored nowhere and logged nowhere.
- A table that holds what was read in, or judged of, an event or a bead
  takes a new row only while that event or bead is live, whoever writes
  it. An erase would not reach the row again.
- Logs, error messages, receipts and work queues never hold source text or
  the database URL. An error about the configuration repeats a setting's
  value only once the value has passed that setting's own check, and
  everything the command prints goes out through `report`, which withholds
  a message that repeats a URL.
- An answer never grows with what it refuses: a refusal lists a bounded
  number of problems, each of bounded length.
- The HTTP service checks a caller's token before it reads any of the
  request body, and keeps a connection open between requests only for a
  caller that has shown one.

### 7. One writer per workspace, and rows commit in order

- Every transaction that writes for a workspace locks its change counter
  before it reads anything it will act on: the engine through
  `core_memory.begin_write` for one scope, or
  `core_memory.begin_workspace_write` for a judge, which reads across the
  scopes of a workspace; governance functions through
  `core_memory.lock_workspace`. No writer takes a row lock on a scope
  first. One lock, taken first, is what keeps writers from deadlocking and
  keeps a pause or a revocation from being overtaken.
- A transaction that holds row locks on the queue never then waits for a
  workspace. An erasure holds the workspace and waits for those rows.
- Every row the engine writes for a workspace, a model call's receipt
  included, carries a `seq` taken from that counter under the lock. A reader that pages by `seq` greater than
  the last one it saw must never miss a row. Never number rows from a
  PostgreSQL sequence or identity column.

### 8. The schema version is fenced

An engine writes only to the schema version it was built for. A released
migration never changes.

Every migration locks `schema_migrations` first, and that lock is the first
one everything else takes, so a call that arrives during a migration waits
holding nothing the migration needs:

- a write starts with `core_memory.begin_write` or
  `core_memory.begin_workspace_write`, which refuse another version;
- every function a role may call starts with `core_memory.hold_schema`;
- a read of several statements locks the table before its first query, so
  its snapshot is never older than a migration it waited for;
- a read of one statement has `schema_migrations` first in its FROM
  clause, which is the order PostgreSQL locks in. Naming it first in the
  select list is not enough.

Tests fail if a function or a store call takes another lock first.

### 9. SQL that cannot be hijacked

- Every function in the schema sets `search_path = pg_catalog, pg_temp`,
  with `pg_temp` last, and names every object it uses with its schema. A
  test fails if a function does not.
- Every function is revoked from `PUBLIC`. The engine role may execute
  `begin_write` and `begin_workspace_write` only; the governor role, the
  governance functions only.
- Engine sessions and migrations set the same search path, and
  `READ COMMITTED`.
- A column that holds what a source said, or a hash of it, is excluded
  from planner statistics (`SET STATISTICS 0`). The source's own time
  (`time_at`) is such a column.
- A caller's SQL is never sent to the database. `admit.rs` in the core
  parses it and writes a query of its own from closed lists of tables,
  functions, types and clauses; every quoted value is a parameter. What is
  not on a list is refused, never passed through, and a new clause of the
  parser breaks the build. Nothing added to those lists may read a table,
  set anything, take a name or a query as text, or make a value much
  larger than what it was given. The scopes a caller may recall from are
  in the definition of every table such a query reads.
- What a refused query is told may hold what its caller wrote, and never
  stored text. It goes to the caller and to no log.

### 10. Nothing is sent without a permit

- Every model call goes through `Store::permit` first. In one transaction
  it checks that the scope is active and has granted the binding's
  destination, checks the budget, reads the text and writes the call's
  receipt. The receipt is committed before any text leaves the engine. A
  refusal sends nothing.
- The destination is derived from the binding's endpoint, never written by
  hand. A binding paid by one person's own plan is a destination of its
  own (`signed-in@` and the host), marked from its provider, never by a
  config. Consent is per scope and per destination, and only a governance
  function gives it.
- Every call goes through the `ModelTransport` trait, or `EmbedTransport`
  for an embedding: one request, with no hidden retry or fallback. Core has
  no code for any one provider.
- A reply shape's `required` lists its fields in the order the instructions'
  example shows them, and a test holds the two together. That is the order
  they are sent in to a provider that writes a reply in the order of its
  schema, so it decides what a model settles first. Such a binding is
  marked `follows_schema_order` from what its adapter says, and the order
  is part of its revision.
- An embedding call is permitted and receipted as a read is, and a vector
  is stored on a read's terms: only for a chunk its call's receipt names,
  whose text still exists and whose scope is still active. A call that
  fails is made again by the queue, after a wait, a counted number of
  times, each with a receipt of its own. A tool call's chunks are never
  embedded.
- A recall query is the caller's own text, not stored text. It is sent to
  the embedder without a receipt, and only when a scope that would be
  searched holds vectors of that embedder and allows its destination now.
  A search confined to chunks sends it only when one of those chunks does.
  One kept to some sources sends it only when a chunk they sent does.
  Asked for the words only, it is sent nowhere. It is never stored or
  logged. Only vectors of scopes that allow the destination now are
  compared, so a scope that takes its consent back is no longer searched
  by meaning.
- A matcher's call goes through `Store::permit_match`, on a judge's terms:
  each bead is decided on its own, the receipt names every bead shown, and
  a tool call is shown as what a model wrote about it. A caller's scopes
  bind it as well: a statement outside them is as one that is not stored,
  whatever was answered of it before. An answer is stored only for beads
  the receipt names, that are live and in an active scope.
- A caller, not the operator, says how much a matcher reads. So it is off
  unless a config names one, its binding must have a budget, a question of
  more statements than the setting allows is refused before anything is
  sent, and no call is made again behind the caller's back.
- A vector never makes a relationship. Recall ranks by it; no edge, verdict
  or type is written from a distance (see invariant 4).
- Nothing a model writes about a chunk is stored. A type is a key of the
  vocabulary, an abstention is one of a fixed set, and anything else the
  model reports is a quote kept as the byte range where it was found in
  the chunk.
- What a model writes about a tool call is stored in `tool_outcomes` and
  nowhere else: two bounded lines and a status from a fixed set. A model
  never sees a tool call's stored text whole. Code shortens it first, by
  rules that are fixed and versioned (`core-memory-core::compress`), and
  the receipt counts the bytes that were sent.
- An abstention is a judgment and is stored. It is never retried as if the
  model had not answered, and never counted as a wrong answer.
- A read is stored only for a chunk its call's receipt names, whose text
  still exists and whose scope is still active. A tool outcome is stored
  only for the event the receipt's chunks belong to, on the same terms.
- The queue, the receipts, the results and the logs hold IDs, counts and
  problem codes. Never source text, and never what a model or a provider
  said.
- A bead of a tool call is the call's event: one bead, with the event's ID,
  however many chunks its text has.
- A judge's call goes through `Store::permit_judgment`, which does for a
  workspace what `permit` does for a scope. Each bead is decided on its own:
  it is shown only while its scope is active and has granted the judge's
  destination, and the receipt names every bead shown.
- A judge is shown a tool call as what a model wrote about it, never as
  its stored text.
- Nothing a judge writes is stored as text. A verdict is one of a fixed
  set, an arrow is a key of the directory, and a name is a byte range of a
  chunk.
- A judgment is stored only for beads its call's receipt names, that are
  live, in a scope that is active, and whose work the call still holds
  under the lease its claim set. Whatever settles a judge's work names
  that lease: a worker whose lease ran out changes nothing.
- A pair an operator names is read once for its request. The nomination
  holds the ID its read's receipt takes, so a second call for it cannot be
  permitted, whoever asks and whatever became of the first. Its work is
  held under a lease from the moment it is written and is never handed
  out by the queue. The caller gives two IDs and a name: no text, verdict,
  model or instructions.
- No receipt is written for a call that is not made: a bead with no other
  to be read with is settled without one, and the beads of a repair, and
  the beads the held arrows of a check are about, are shown all together
  or not at all. The beads a check shows between them are each decided on
  their own.
- A call carries its receipt's ID out of the engine only under a header
  its binding names (`request_id_header`), beside the request and never in
  the prompt. Nothing else identifies a call outside the engine: no code
  matches a record to a call by a time, a size or the beads it read.
- What became of a call with no result, or one in doubt, is said only by
  an operator, through `core_memory.resolve_call`, and only for a call
  that carried its ID, named with the purpose, binding revision,
  destination and attempt of its permit. A finding is a statement about
  the call: one row of `call_resolutions`, and nothing else. It never
  frees a reservation, stores or settles a read or a judgment, releases a
  held arrow, queues or retries work, or permits a call. A call's own
  result is never overwritten, and one that arrives after a finding is
  stored as ever: where the two disagree both are kept and the call counts
  as open.

---

## Working in this repo

```bash
cargo fmt --all
cargo +1.99 clippy --workspace --all-targets --all-features -- -D warnings   # CI's lint toolchain
cargo test --workspace
python3 scripts/check_layering.py
```

Tests that touch the store need a PostgreSQL server (15 or newer) and run
behind the `postgres-tests` feature. Each test creates and drops its own
database:

```bash
export CORE_MEMORY_TEST_DATABASE_URL=postgresql://postgres:secret@127.0.0.1:5432/postgres
cargo test --workspace --all-features
```

The tests of recall by meaning need a server that has the `vector`
extension (pgvector) to install, such as the `pgvector/pgvector` images.
On a server without it they say so and pass without searching. CI sets
`CORE_MEMORY_TEST_PGVECTOR=required`, which fails them there instead.

There is no in-memory store. The engine's guarantees are transactional, so
they are tested against PostgreSQL.

Between releases `main` carries a development version, the last release's
next patch number with `-dev` (`2.10.1-dev` after 2.10.0), so that a build
of it does not say it is the release. Only a release and the step after it
change the version; [`RELEASING.md`](RELEASING.md) says how. Leave it alone
in any other change.

Requirement IDs in comments (ING-03, CHK-04, REC-01, ...) refer to the Core
Memory Engine PRD v1.1. Where the PRD and `docs/architecture.md` differ, the
architecture document is current.
