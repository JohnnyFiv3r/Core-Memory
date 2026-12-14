-- Core Memory engine schema, version 8: a pair an operator names.
--
-- A judge reads a bead against the beads near it in time and those of the
-- events its source names. Two statements far apart, with other talk
-- between, never stand in one window, so no judge is ever asked how they
-- relate. The engine's code picks no pair and will not start to: a score
-- is never evidence. But an operator, or a host acting for one, may know
-- of two beads that belong together, and can now name them.
--
-- A nomination is one request, under a name its operator chose, to have
-- the judge read one stored bead beside one other. Nothing else about the
-- read is the caller's: the judge, its instructions, what a reply must
-- hold and how it is stored are those of every read. Each bead is shown
-- only while its scope is active and allows the judge's destination, the
-- day's budget is checked, and the receipt is written before anything is
-- sent. An arrow that ends a bead, and a contradiction, wait for the
-- check that every such arrow waits for.
--
--   nominations     one row for each request: its workspace, its name,
--                   the two beads, and the ID its read's receipt takes.
--                   IDs and a name. No text.
--   work            `pair_read` is the work of one nomination, held under
--                   a lease of its own for as long as its read is made.
--   outbound_calls  `pair_read` is the purpose of that read's call, and of
--                   the one repair of its reply.
--
-- A request is read once. Its receipt takes the ID its nomination holds,
-- and a receipt has one ID, so a second read of the same request cannot
-- be permitted, whoever asks. A request asked again is answered from what
-- is stored. The same name with other beads is refused: the row says
-- which two it named.
--
-- A row is never changed or deleted. Erasing a bead leaves it: it holds
-- two IDs and a name, and says nothing of what either bead held. The work
-- of a read that was under way goes with the bead it was read for, as all
-- queued work does.
--
-- Nothing a host reads changes shape. A nominated read's verdicts are rows
-- of `verdicts` like any other, of a first read (`read_no` 1), and its
-- edges are rows of `edges`. `judge_reads` says in a comment that a bead
-- is new in at most one read. That holds for the reads a judge is handed
-- from the queue. A nominated read is found by its call's purpose.

CREATE TABLE core_memory.nominations (
    workspace_id text NOT NULL REFERENCES core_memory.workspaces,
    seq bigint NOT NULL CHECK (seq > 0),
    -- The operator's own name for the request: letters, digits, `.`, `_`,
    -- `:` and `-`. It is not source text, and nothing is read from it.
    request_id text NOT NULL
        CHECK (request_id ~ '^[A-Za-z0-9][A-Za-z0-9._:-]{0,127}$'),
    -- The bead the judge reads as the new memory.
    new_bead uuid NOT NULL REFERENCES core_memory.beads,
    -- The bead shown beside it.
    other_bead uuid NOT NULL REFERENCES core_memory.beads,
    -- The ID the receipt of its read takes, and the key of its queued
    -- work. No receipt has it until the read is permitted.
    call_id uuid NOT NULL UNIQUE,
    nominated_at timestamptz NOT NULL,
    PRIMARY KEY (workspace_id, seq),
    -- A name is one request, for good.
    UNIQUE (workspace_id, request_id),
    CHECK (new_bead <> other_bead)
);

-- A request's name is its operator's. The planner keeps no sample of it:
-- a host may build names from things of its own.
ALTER TABLE core_memory.nominations ALTER COLUMN request_id SET STATISTICS 0;

-- A nomination names two live beads of source content of its own
-- workspace. A bead of another workspace is refused as one that does not
-- exist is.
CREATE FUNCTION core_memory.nominations_keep_their_shape() RETURNS trigger
LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp
AS $$
BEGIN
    IF (SELECT pg_catalog.count(*)
          FROM core_memory.beads AS b
         WHERE b.bead_id IN (NEW.new_bead, NEW.other_bead)
           AND b.state = 'live'
           AND b.kind IN ('chunk', 'tool')
           AND b.workspace_id = NEW.workspace_id) = 2
    THEN
        RETURN NEW;
    END IF;
    RAISE EXCEPTION
        'core_memory.nominations takes a row only for two live beads of source content of its workspace'
        USING ERRCODE = 'restrict_violation';
END
$$;

REVOKE ALL ON FUNCTION core_memory.nominations_keep_their_shape() FROM PUBLIC;

CREATE TRIGGER nominations_fixed BEFORE UPDATE OR DELETE ON core_memory.nominations
    FOR EACH ROW EXECUTE FUNCTION core_memory.refuse_change();
CREATE TRIGGER nominations_shape BEFORE INSERT ON core_memory.nominations
    FOR EACH ROW EXECUTE FUNCTION core_memory.nominations_keep_their_shape();
CREATE TRIGGER nominations_no_truncate BEFORE TRUNCATE ON core_memory.nominations
    FOR EACH STATEMENT EXECUTE FUNCTION core_memory.refuse_change();

-- The engine writes a nomination once and reads it to answer its request.
GRANT SELECT, INSERT ON core_memory.nominations TO core_memory_engine;
ALTER TABLE core_memory.nominations ENABLE ROW LEVEL SECURITY;
CREATE POLICY engine ON core_memory.nominations TO core_memory_engine
    USING (true) WITH CHECK (true);

-- The read of a nomination is a kind of queued work and a purpose of a
-- model call. Like a judge's, its call names beads and no scope: the
-- rules of 0004 that say which purposes name a scope already put it there.
ALTER TABLE core_memory.work
    DROP CONSTRAINT work_kind_check,
    ADD CONSTRAINT work_kind_check
        CHECK (kind IN ('chunk_read', 'tool_read', 'judge', 'second_read', 'embed',
                        'pair_read'));

ALTER TABLE core_memory.outbound_calls
    DROP CONSTRAINT outbound_calls_purpose_check,
    ADD CONSTRAINT outbound_calls_purpose_check
        CHECK (purpose IN ('chunk_read', 'tool_read', 'judge', 'second_read', 'embed',
                           'pair_read'));

-- One judge reads in a workspace at a time, and the read of a nomination
-- is a judge reading. This finds the one.
DROP INDEX core_memory.work_judging_idx;
CREATE INDEX work_judging_idx ON core_memory.work (workspace_id)
    WHERE state = 'leased' AND kind IN ('judge', 'second_read', 'pair_read');

-- A call that reads a pair is a nomination's own: its first call has the
-- ID the nomination holds, its repair names that call, and both show the
-- nomination's two beads and no other. So what was sent for a request is
-- found from the request, and nothing is sent as a pair read that no
-- operator named.
CREATE FUNCTION core_memory.pair_reads_are_nominated() RETURNS trigger
LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp
AS $$
BEGIN
    IF EXISTS (
        SELECT 1
          FROM core_memory.nominations AS n
         WHERE n.call_id = coalesce(NEW.repairs, NEW.call_id)
           AND n.workspace_id = NEW.workspace_id
           AND cardinality(NEW.bead_ids) = 2
           AND NEW.bead_ids @> ARRAY[n.new_bead, n.other_bead]
    ) THEN
        RETURN NEW;
    END IF;
    RAISE EXCEPTION
        'core_memory.outbound_calls takes a pair read only for a nomination and its two beads'
        USING ERRCODE = 'restrict_violation';
END
$$;

REVOKE ALL ON FUNCTION core_memory.pair_reads_are_nominated() FROM PUBLIC;

CREATE TRIGGER outbound_calls_pair BEFORE INSERT ON core_memory.outbound_calls
    FOR EACH ROW WHEN (NEW.purpose = 'pair_read')
    EXECUTE FUNCTION core_memory.pair_reads_are_nominated();

-- A rejected reply is repaired once. For a nomination the table says so:
-- its read is one call, and at most one more that repairs it.
CREATE UNIQUE INDEX outbound_calls_pair_repair_idx ON core_memory.outbound_calls (repairs)
    WHERE purpose = 'pair_read';
