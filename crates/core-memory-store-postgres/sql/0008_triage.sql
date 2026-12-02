-- Migration 8: a triage before the judge.
--
-- A judge reads every new bead beside the beads near it. Much of what a
-- conversation holds changes nothing that was said before: a greeting,
-- thanks, a reaction. A triage is a cheaper model asked one question of
-- the new beads before the judge reads them: does this say anything a
-- judge should read for? A bead it sets aside is passed over. It is stored
-- and searched as any other, is shown beside later beads, and may be
-- related by their reads. It is only not given a read of its own.
--
-- A triage is configured, and without one nothing here is written.
--
--   outbound_calls.purpose  `triage`: a call that sorts new beads. Like a
--                           judge's call it is shown beads of every scope
--                           of the workspace that allows it, and its
--                           receipt names every bead shown.
--   triage_reads            one row for each triage whose reply was
--                           stored: the beads it sorted and, of them, the
--                           ones passed over. IDs only.
--
-- Nothing a host reads changes shape. A bead that was passed over has no
-- verdict of its own read: `triage_reads.passed_over` says which those are.

ALTER TABLE core_memory.outbound_calls
    DROP CONSTRAINT outbound_calls_purpose_check,
    ADD CONSTRAINT outbound_calls_purpose_check
        CHECK (purpose IN ('chunk_read', 'tool_read', 'judge', 'second_read', 'embed',
                           'triage'));

-- What a triage sorted. Like `judge_reads` it holds IDs and revisions and
-- no text, so it is kept when a bead it names is erased.
CREATE TABLE core_memory.triage_reads (
    call_id uuid PRIMARY KEY REFERENCES core_memory.outbound_calls,
    workspace_id text NOT NULL REFERENCES core_memory.workspaces,
    seq bigint NOT NULL CHECK (seq > 0),
    -- The new beads the reply answered for.
    sorted_beads uuid[] NOT NULL CHECK (cardinality(sorted_beads) > 0),
    -- Of them, those passed over: a judge was not asked to read them as
    -- new. The others went on to their read.
    passed_over uuid[] NOT NULL CHECK (passed_over <@ sorted_beads),
    triage_rev integer NOT NULL CHECK (triage_rev > 0),
    binding_id text NOT NULL,
    binding_rev bytea NOT NULL CHECK (octet_length(binding_rev) = 32),
    model text NOT NULL,
    sorted_at timestamptz NOT NULL,
    UNIQUE (workspace_id, seq)
);

CREATE INDEX triage_reads_passed_over_idx ON core_memory.triage_reads USING gin (passed_over);

CREATE TRIGGER triage_reads_fixed BEFORE UPDATE OR DELETE ON core_memory.triage_reads
    FOR EACH ROW EXECUTE FUNCTION core_memory.refuse_change();
CREATE TRIGGER triage_reads_no_truncate BEFORE TRUNCATE ON core_memory.triage_reads
    FOR EACH STATEMENT EXECUTE FUNCTION core_memory.refuse_change();

-- The engine writes what a triage sorted once, and reads it.
GRANT SELECT, INSERT ON core_memory.triage_reads TO core_memory_engine;
ALTER TABLE core_memory.triage_reads ENABLE ROW LEVEL SECURITY;
CREATE POLICY engine ON core_memory.triage_reads TO core_memory_engine
    USING (true) WITH CHECK (true);
