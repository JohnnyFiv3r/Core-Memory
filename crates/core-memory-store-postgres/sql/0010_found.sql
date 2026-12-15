-- Migration 10: a judge's read says which beads a search found for it.
--
-- A read is shown the beads nearest in time to the new ones, and since
-- this migration a few from further back that hold a new bead's words.
-- `window_beads` stays what it was: the beads chosen by time, which the
-- next read's window opens from and a check is taken between. What a
-- search found is kept beside it, so a read still names every bead it
-- was shown.
--
-- Rows written before this migration showed none, and say so.

ALTER TABLE core_memory.judge_reads
    ADD COLUMN found_beads uuid[] NOT NULL DEFAULT '{}';
