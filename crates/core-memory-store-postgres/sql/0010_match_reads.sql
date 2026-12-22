-- Core Memory engine schema, version 10: a question asked of statements.
--
-- A caller that selects may ask a yes-or-no question of each of the
-- statements its query comes down to (`sem_match`), and a host may ask one
-- of statements it names. A model reads each statement as it is stored and
-- answers `yes`, `no` or `unsure`. This happens only where an operator has
-- set a model for it, for statements of scopes that allow that model's
-- destination, within the day's budget, and with a receipt written before
-- anything is sent, as every model call is made.
--
--   match_reads     what a model answered: one row for each statement and
--                   question a model has read. So the same question asked
--                   again, as by the next page of a query, costs nothing
--                   and gets the same answers.
--   outbound_calls  `match` is the purpose of such a call. Like a judge's,
--                   it may show beads of every scope of the workspace that
--                   allows it, so it names beads and no scope.
--
-- An answer is one of three words. The question is not stored: its row has
-- a hash of it, made with the workspace's secret key, by which the same
-- question is found and nothing can be read back. An answer picks rows for
-- a caller that asks. It is no fact about the statement: no type, verdict,
-- edge or standing is ever taken from it, and recall does not read it.
--
-- An answer was read in a statement's text, so it goes when the statement
-- is erased, in the same transaction. Nothing else deletes one, and none
-- is written for a statement that is not live.
--
-- Nothing a host reads changes shape. `outbound_calls` and `call_outcomes`
-- may hold a purpose a host has not seen before. A call that matches is
-- made while its caller waits, so it is no queue's work, and
-- `call_outcomes` counts no work for it.

CREATE TABLE core_memory.match_reads (
    workspace_id text NOT NULL REFERENCES core_memory.workspaces,
    seq bigint NOT NULL CHECK (seq > 0),
    bead_id uuid NOT NULL REFERENCES core_memory.beads,
    scope text NOT NULL REFERENCES core_memory.scopes,
    call_id uuid NOT NULL REFERENCES core_memory.outbound_calls,
    -- HMAC-SHA-256 of the question under the workspace's key.
    question_key bytea NOT NULL CHECK (pg_catalog.octet_length(question_key) = 32),
    -- What answered: the binding, its model and the instructions. Another
    -- one has not read the statement, and is asked.
    binding_id text NOT NULL,
    binding_rev bytea NOT NULL CHECK (pg_catalog.octet_length(binding_rev) = 32),
    answer text NOT NULL CHECK (answer IN ('yes', 'no', 'unsure')),
    read_at timestamptz NOT NULL,
    PRIMARY KEY (workspace_id, seq),
    UNIQUE (bead_id, question_key, binding_rev)
);

-- The planner keeps no sample of the keys. They say which statements were
-- asked the same thing, and serve no plan: a row is found by its bead.
ALTER TABLE core_memory.match_reads ALTER COLUMN question_key SET STATISTICS 0;

CREATE TRIGGER match_reads_fixed BEFORE UPDATE ON core_memory.match_reads
    FOR EACH ROW EXECUTE FUNCTION core_memory.refuse_change();
CREATE TRIGGER match_reads_only_erase BEFORE DELETE ON core_memory.match_reads
    FOR EACH ROW EXECUTE FUNCTION core_memory.deleted_only_when_a_bead_is_erased('bead_id');
CREATE TRIGGER match_reads_live BEFORE INSERT ON core_memory.match_reads
    FOR EACH ROW EXECUTE FUNCTION core_memory.stored_only_for_live_beads('bead_id');
CREATE TRIGGER match_reads_no_truncate BEFORE TRUNCATE ON core_memory.match_reads
    FOR EACH STATEMENT EXECUTE FUNCTION core_memory.refuse_change();

-- What was answered of a bead goes with it, in the statement that marks the
-- bead erased. A bead is changed in no other way.
CREATE FUNCTION core_memory.match_reads_go_with_their_beads() RETURNS trigger
LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp
AS $$
BEGIN
    DELETE FROM core_memory.match_reads AS m
     USING erased_beads AS b
     WHERE m.bead_id = b.bead_id AND b.state = 'erased';
    RETURN NULL;
END
$$;

REVOKE ALL ON FUNCTION core_memory.match_reads_go_with_their_beads() FROM PUBLIC;

CREATE TRIGGER beads_erase_match_reads AFTER UPDATE ON core_memory.beads
    REFERENCING NEW TABLE AS erased_beads
    FOR EACH STATEMENT EXECUTE FUNCTION core_memory.match_reads_go_with_their_beads();

-- The engine stores an answer once and reads it when the question is asked
-- again.
GRANT SELECT, INSERT ON core_memory.match_reads TO core_memory_engine;
ALTER TABLE core_memory.match_reads ENABLE ROW LEVEL SECURITY;
CREATE POLICY engine ON core_memory.match_reads TO core_memory_engine
    USING (true) WITH CHECK (true);

ALTER TABLE core_memory.outbound_calls
    DROP CONSTRAINT outbound_calls_purpose_check,
    ADD CONSTRAINT outbound_calls_purpose_check
        CHECK (purpose IN ('chunk_read', 'tool_read', 'judge', 'second_read', 'embed',
                           'pair_read', 'match'));
