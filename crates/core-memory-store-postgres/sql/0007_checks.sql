-- Core Memory engine schema, version 7: a contradiction waits for its check.
--
-- An arrow that changes what a reader takes as current is written only
-- after a second read gives it again. Until now that second read was the
-- first read made again: asked what the new memory is related to, a judge
-- could leave the held arrow out, and leaving it out counted as a no. It
-- is now a check, with a question of its own: of every memory it is
-- shown, whether that memory still stands. It has to answer for each.
--
-- A contradiction waits for the same check. It ends nothing, but it is
-- shown first to every later read while both statements are current, an
-- answer reports it, and an edge is never deleted: one that should not
-- have been written stays for good. So a statement may now wait with two
-- kinds of arrow at once, the one that would end beads and the
-- contradictions, and one check settles them all.
--
--   pending_chains  one row for each kind of arrow a statement waits
--                   with: `repl` or `withdraws`, with the one or two beads
--                   it would end, and `!contradicts`, with every bead the
--                   statement was said to contradict.
--   verdicts.note   a contradiction that waits, or that its check did not
--                   give again, says so as an arrow that ends currency
--                   does.
--
-- Nothing a host reads changes shape. bead_state, bead_text, links and
-- revised_beads read the tables they read. A verdict of `!contradicts`
-- may now carry a note, and its edge is written by the check, some
-- seconds after the read.

ALTER TABLE core_memory.pending_chains
    DROP CONSTRAINT pending_chains_pkey,
    DROP CONSTRAINT pending_chains_arrow_check,
    DROP CONSTRAINT pending_chains_head_beads_check,
    ADD PRIMARY KEY (source_bead, arrow),
    ADD CONSTRAINT pending_chains_arrow_check
        CHECK (arrow IN ('repl', 'withdraws', '!contradicts')),
    -- A statement ends one or two beads. It may contradict any number.
    ADD CONSTRAINT pending_chains_head_beads_check
        CHECK (cardinality(head_beads) >= 1
               AND (arrow = '!contradicts' OR cardinality(head_beads) <= 2));

-- A statement replaces or withdraws, and never both: its beads are ended
-- with one arrow.
CREATE UNIQUE INDEX pending_chains_one_chain_idx ON core_memory.pending_chains (source_bead)
    WHERE arrow IN ('repl', 'withdraws');

ALTER TABLE core_memory.verdicts
    DROP CONSTRAINT verdicts_check3,
    ADD CONSTRAINT verdicts_note_arrow_check
        CHECK (note IS NULL OR arrow IN ('repl', 'withdraws', '!contradicts'));
