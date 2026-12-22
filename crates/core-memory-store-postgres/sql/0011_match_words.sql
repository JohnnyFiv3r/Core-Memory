-- Core Memory engine schema, version 11: the words that answer a question.
--
-- A caller that selects may ask which words of a statement answer a
-- question (`sem_extract`), as it may ask one that is answered by yes or no
-- (`sem_match`, version 10). The model gives words, the engine looks for
-- them in the statement, and keeps where they stand:
--
--   match_reads.answer      `words` where the statement gives an answer and
--                           `none` where a model read it and found none,
--                           beside the `yes`, `no` and `unsure` of a
--                           yes-or-no question.
--   match_reads.byte_start  where the words stand in the statement's text,
--   match_reads.byte_end    in bytes of UTF-8, the end not included. Only
--                           with `words`.
--
-- The words themselves are not stored. They are read from the statement's
-- text, so what a caller is given is always what a source wrote, and an
-- erase that takes the text leaves nothing of them.
--
-- `binding_rev` covers what was asked for, so an answer to one kind of
-- question is never found for the other. A call that asks for words is a
-- `match` in `outbound_calls`, as every question of statements is. No table,
-- view or function a host reads is changed.

ALTER TABLE core_memory.match_reads
    ADD COLUMN byte_start bigint,
    ADD COLUMN byte_end bigint,
    DROP CONSTRAINT match_reads_answer_check,
    ADD CONSTRAINT match_reads_answer_check
        CHECK (answer IN ('yes', 'no', 'unsure', 'words', 'none')),
    ADD CONSTRAINT match_reads_words_check
        CHECK (CASE WHEN answer = 'words'
                    THEN byte_start IS NOT NULL AND byte_end IS NOT NULL
                         AND byte_start >= 0 AND byte_end > byte_start
                    ELSE byte_start IS NULL AND byte_end IS NULL END);

-- The planner keeps no sample of where in a text something stands.
ALTER TABLE core_memory.match_reads ALTER COLUMN byte_start SET STATISTICS 0;
ALTER TABLE core_memory.match_reads ALTER COLUMN byte_end SET STATISTICS 0;
