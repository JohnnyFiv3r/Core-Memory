-- Core Memory engine schema, version 9: what became of a call that never
-- said.
--
-- A call's receipt is committed before anything is sent, and how the call
-- ended is written after. A worker that dies between the two leaves a
-- receipt and nothing else: its text may have been sent. A transport can
-- also say it does not know (`in_doubt`). The engine never sends such a
-- call again by itself, and what it reserved stays counted. But nothing
-- here could say, later, that someone had found out what happened.
--
-- Finding out needs something that identifies the call outside the
-- engine. So a binding may name a request header, and each call made
-- through it then carries its own ID under that header, beside the
-- request and never in it. A provider or a gateway that keeps a record of
-- its requests by that header can be asked about the call afterwards.
--
--   outbound_calls.request_id_header  the header the call's ID was sent
--                                     under, or NULL: nothing was sent
--                                     that could find the call again.
--   outbound_calls.held_until         the end of the lease the call's work
--                                     was held under when it was permitted.
--                                     The call is being made until then.
--   call_resolutions                  one row for a call whose outcome was
--                                     open: what an operator found in the
--                                     provider's or a gateway's record,
--                                     who says so, and where it is kept.
--   resolve_call                      the governance function that writes
--                                     it.
--   call_outcomes                     a read view: each call with how it
--                                     ended, what was found, the outcome
--                                     that follows from the two, and the
--                                     work still queued for what it read.
--
-- A resolution is a statement about a call and changes nothing else. The
-- call's reservation stays counted against the day's budget. No verdict,
-- edge or read is written from it, no held arrow is released, no work is
-- settled, queued or retried, and no call is permitted because of it.
-- Whatever the engine still owes for what the call was reading, it owes
-- as before.
--
-- A call that carried no ID takes no finding: a time, a bead or an
-- operator's word alone does not identify it. Every receipt written
-- before this version is such a call. Only its own result can say what
-- became of it.
--
-- Nothing a host reads changes shape, except that `outbound_calls` has two
-- more columns. Both are NULL on every receipt written before.

ALTER TABLE core_memory.outbound_calls
    ADD COLUMN held_until timestamptz,
    -- A header's name, in lower case. Not a value: the value is call_id.
    ADD COLUMN request_id_header text
        CHECK (request_id_header ~ '^[a-z0-9][a-z0-9-]{0,63}$');

-- What an operator found out about a call whose outcome was open. A row
-- is never changed or deleted, and a call has at most one. It holds IDs,
-- two words from fixed sets, a reference and who says so: nothing of what
-- was sent, and nothing a model or a provider wrote.
CREATE TABLE core_memory.call_resolutions (
    workspace_id text NOT NULL REFERENCES core_memory.workspaces,
    seq bigint NOT NULL CHECK (seq > 0),
    call_id uuid NOT NULL UNIQUE REFERENCES core_memory.outbound_calls,
    finding text NOT NULL CHECK (finding IN (
        -- The model did not process the request: it never arrived, or it
        -- was turned away before the model ran.
        'not_processed',
        -- The model processed the request, and the engine kept no reply.
        'processed'
    )),
    -- Whose record says so. Both are found by the ID the call carried.
    evidence text NOT NULL CHECK (evidence IN (
        'provider_record',  -- of whoever ran the model at the destination
        'gateway_record'    -- of a gateway or proxy the request went through
    )),
    -- Where that record is kept: the record's own ID, a ticket's, or a
    -- digest of a saved copy. One plain token, so that no sentence fits.
    reference text NOT NULL
        CHECK (reference ~ '^[A-Za-z0-9][A-Za-z0-9._:-]{0,127}$'),
    actor text NOT NULL CHECK (btrim(actor) <> '' AND octet_length(actor) <= 256),
    resolved_at timestamptz NOT NULL,
    PRIMARY KEY (workspace_id, seq)
);

-- A reference and an actor are the operator's own. The planner keeps no
-- sample of either: a host may build them from things of its own.
ALTER TABLE core_memory.call_resolutions
    ALTER COLUMN reference SET STATISTICS 0,
    ALTER COLUMN actor SET STATISTICS 0;

-- A resolution is of a call of its own workspace that carried its ID, and
-- only while how the call ended is not known. Whoever writes it.
CREATE FUNCTION core_memory.call_resolutions_keep_their_shape() RETURNS trigger
LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp
AS $$
BEGIN
    IF EXISTS (
        SELECT 1
          FROM core_memory.outbound_calls AS o
         WHERE o.call_id = NEW.call_id
           AND o.workspace_id = NEW.workspace_id
           AND o.request_id_header IS NOT NULL
           AND NOT EXISTS (
               SELECT 1 FROM core_memory.outbound_results AS r
                WHERE r.call_id = o.call_id AND r.result <> 'in_doubt')
    ) THEN
        RETURN NEW;
    END IF;
    RAISE EXCEPTION
        'core_memory.call_resolutions takes a row only for a call of its workspace that carried its ID and has no known outcome'
        USING ERRCODE = 'restrict_violation';
END
$$;

REVOKE ALL ON FUNCTION core_memory.call_resolutions_keep_their_shape() FROM PUBLIC;

CREATE TRIGGER call_resolutions_fixed BEFORE UPDATE OR DELETE ON core_memory.call_resolutions
    FOR EACH ROW EXECUTE FUNCTION core_memory.refuse_change();
CREATE TRIGGER call_resolutions_shape BEFORE INSERT ON core_memory.call_resolutions
    FOR EACH ROW EXECUTE FUNCTION core_memory.call_resolutions_keep_their_shape();
CREATE TRIGGER call_resolutions_no_truncate BEFORE TRUNCATE ON core_memory.call_resolutions
    FOR EACH STATEMENT EXECUTE FUNCTION core_memory.refuse_change();

-- The engine reads a resolution and cannot write one: only an operator
-- says what became of a call, through resolve_call.
GRANT SELECT ON core_memory.call_resolutions TO core_memory_engine;
ALTER TABLE core_memory.call_resolutions ENABLE ROW LEVEL SECURITY;
CREATE POLICY engine ON core_memory.call_resolutions FOR SELECT TO core_memory_engine
    USING (true);

-- Each call, with how it ended as the engine recorded it (`result`), what
-- an operator found (`finding`), and the outcome that follows from the two
-- (`effective`):
--
--   accepted, rejected, refused, not_sent, failed
--                  the call's own result, where it has one that says what
--                  happened.
--   not_processed, processed
--                  what was found, for a call with no result or one that
--                  was in doubt.
--   in_flight      no result yet, and the lease its work was held under
--                  has not run out: it is being made.
--   unresolved     no result, or one in doubt, and nothing found.
--   contradicted   a result that arrived after the finding says otherwise:
--                  a reply came from a request found not processed, or a
--                  request found processed was never sent or was turned
--                  away. Both stay as they are, and the call counts as
--                  open.
--
-- A result of `refused` goes with either finding: a model that declined
-- processed the request, and a request that did not fit was not. A result
-- of `in_doubt` says nothing either way, and leaves what was found.
--
-- The work columns count what the engine still has queued, of the call's
-- own kind, for what the call was reading: `work_held` under a lease that
-- is running, `work_lapsed` under one that ran out, `work_ready` waiting,
-- `work_failed` set aside. They say what is owed now, whichever call it
-- was last tried with. A judge's receipt names every bead it showed, so
-- for a judge's call they also count a bead that stood beside the new one
-- and waits for a read of its own.
--
-- A lease is running or not by the database's clock when the statement
-- that reads the view began. A statement that waited, as resolve_call
-- waits for the workspace, therefore takes a call for in flight a little
-- longer, never less long.
--
-- The view runs with the reader's rights. A role reads it with SELECT,
-- and a policy, on outbound_calls, outbound_results, call_resolutions,
-- work and chunks. Without a policy on one of them its rows are not seen,
-- and the view answers as if they were not there.
CREATE VIEW core_memory.call_outcomes WITH (security_invoker = true) AS
SELECT o.workspace_id,
       o.seq,
       o.call_id,
       o.purpose,
       o.attempt,
       o.repairs,
       o.destination,
       o.binding_id,
       o.binding_rev,
       o.model,
       o.reserved_tokens,
       o.permitted_at,
       o.held_until,
       o.request_id_header,
       r.result,
       r.input_tokens,
       r.output_tokens,
       r.finished_at,
       x.finding,
       x.evidence,
       x.reference,
       x.actor AS resolved_by,
       x.resolved_at,
       CASE
           WHEN r.result IN ('accepted', 'rejected') AND x.finding = 'not_processed'
               THEN 'contradicted'
           WHEN r.result IN ('not_sent', 'failed') AND x.finding = 'processed'
               THEN 'contradicted'
           WHEN r.result <> 'in_doubt' THEN r.result
           WHEN x.finding IS NOT NULL THEN x.finding
           WHEN r.result IS NULL AND o.held_until >= pg_catalog.statement_timestamp()
               THEN 'in_flight'
           ELSE 'unresolved'
       END AS effective,
       w.ready AS work_ready,
       w.held AS work_held,
       w.lapsed AS work_lapsed,
       w.failed AS work_failed
  FROM core_memory.outbound_calls AS o
  LEFT JOIN core_memory.outbound_results AS r ON r.call_id = o.call_id
  LEFT JOIN core_memory.call_resolutions AS x ON x.call_id = o.call_id
 CROSS JOIN LATERAL (
       SELECT count(*) FILTER (WHERE q.state = 'ready') AS ready,
              count(*) FILTER (WHERE q.state = 'leased'
                                 AND q.leased_until >= pg_catalog.statement_timestamp()) AS held,
              count(*) FILTER (WHERE q.state = 'leased'
                                 AND q.leased_until < pg_catalog.statement_timestamp()) AS lapsed,
              count(*) FILTER (WHERE q.state = 'failed') AS failed
         FROM core_memory.work AS q
        WHERE q.kind = o.purpose
          AND q.workspace_id = o.workspace_id
          AND q.item_id = ANY (CASE o.purpose
              -- A named pair's work has the ID its first call took.
              WHEN 'pair_read' THEN ARRAY[coalesce(o.repairs, o.call_id)]
              -- A check's work is the bead its arrows run from: the one
              -- new bead, which a receipt lists last.
              WHEN 'second_read' THEN ARRAY[o.bead_ids[cardinality(o.bead_ids)]]
              WHEN 'judge' THEN o.bead_ids
              -- A tool call is read whole, as its event.
              WHEN 'tool_read' THEN ARRAY(
                  SELECT c.event_id FROM core_memory.chunks AS c
                   WHERE c.chunk_id = ANY (o.chunk_ids))
              ELSE o.chunk_ids
          END)
  ) AS w;

-- The engine's own command reads it. A host grants it to roles of its own.
REVOKE ALL ON core_memory.call_outcomes FROM PUBLIC;
GRANT SELECT ON core_memory.call_outcomes TO core_memory_engine;

-- Records what an operator found out about one call whose outcome is
-- open. The caller says which call it means by more than its ID: the
-- purpose, binding revision, destination and attempt of the permit the
-- evidence is about. All four must be the receipt's, so evidence about a
-- repair, a check or a call through another binding is not taken for this
-- one.
--
-- Returns one of:
--   resolved        the finding is recorded.
--   unchanged       the same finding, evidence and reference are recorded
--                   already. Nothing was written, and whoever recorded it
--                   first stays its actor.
--   conflicts       something else is recorded for the call. It stands.
--   unknown_call    no call of that workspace has the ID.
--   not_this_call   the receipt's purpose, binding revision, destination
--                   or attempt is not what was said.
--   outcome_known   the call has a result that says what happened, so
--                   nothing is owed for it, whether or not it carried an
--                   ID.
--   no_request_id   the call has not said how it ended, and it carried
--                   no ID: no record can be known to be of it, so no
--                   finding is taken, now or later.
--   in_flight       the call carried its ID and is being made.
--
-- The last three are asked in that order, so each means one thing. A call
-- that said how it ended is never answered as one nobody can account for.
-- no_request_id comes before in_flight because asking again later would
-- not get a finding taken. It says nothing of whether the call is over:
-- one with no result may still record its own, while its lease runs or
-- after, and is then answered outcome_known.
--
-- It takes the workspace, as the write that records a call's own result
-- does, so the two never interleave: a result that arrives late is
-- written before this reads, or after this has committed. It writes one
-- row and changes nothing else.
CREATE FUNCTION core_memory.resolve_call(
    in_workspace text,
    target uuid,
    of_purpose text,
    of_binding_rev bytea,
    of_destination text,
    of_attempt integer,
    new_finding text,
    new_evidence text,
    new_reference text,
    new_actor text
) RETURNS text
LANGUAGE plpgsql VOLATILE SECURITY DEFINER
SET search_path = pg_catalog, pg_temp
AS $$
DECLARE
    seen record;
BEGIN
    PERFORM core_memory.hold_schema();
    IF new_finding IS NULL OR new_finding NOT IN ('not_processed', 'processed') THEN
        RAISE EXCEPTION 'a finding is not_processed or processed'
            USING ERRCODE = 'invalid_parameter_value';
    END IF;
    IF new_evidence IS NULL OR new_evidence NOT IN ('provider_record', 'gateway_record') THEN
        RAISE EXCEPTION 'evidence is a provider_record or a gateway_record'
            USING ERRCODE = 'invalid_parameter_value';
    END IF;
    IF new_reference IS NULL OR new_reference !~ '^[A-Za-z0-9][A-Za-z0-9._:-]{0,127}$' THEN
        RAISE EXCEPTION 'a reference is one token of at most 128 letters, digits, and . _ : -'
            USING ERRCODE = 'invalid_parameter_value';
    END IF;
    IF new_actor IS NULL OR btrim(new_actor) = '' OR octet_length(new_actor) > 256 THEN
        RAISE EXCEPTION 'an actor is 1 to 256 bytes'
            USING ERRCODE = 'invalid_parameter_value';
    END IF;
    -- A workspace is never removed, so this needs no lock. One that does
    -- not exist cannot be held.
    IF NOT EXISTS (SELECT 1 FROM core_memory.workspaces AS s
                    WHERE s.workspace_id = in_workspace) THEN
        RETURN 'unknown_call';
    END IF;
    PERFORM core_memory.lock_workspace(in_workspace);
    SELECT c.purpose, c.binding_rev, c.destination, c.attempt, c.request_id_header,
           c.result, c.finding, c.evidence, c.reference, c.effective
      INTO seen
      FROM core_memory.call_outcomes AS c
     WHERE c.call_id = target AND c.workspace_id = in_workspace;
    IF NOT FOUND THEN
        RETURN 'unknown_call';
    END IF;
    IF seen.purpose IS DISTINCT FROM of_purpose
        OR seen.binding_rev IS DISTINCT FROM of_binding_rev
        OR seen.destination IS DISTINCT FROM of_destination
        OR seen.attempt IS DISTINCT FROM of_attempt THEN
        RETURN 'not_this_call';
    END IF;
    IF seen.finding IS NOT NULL THEN
        IF seen.finding = new_finding AND seen.evidence = new_evidence
            AND seen.reference = new_reference THEN
            RETURN 'unchanged';
        END IF;
        RETURN 'conflicts';
    END IF;
    IF seen.result IS NOT NULL AND seen.result <> 'in_doubt' THEN
        RETURN 'outcome_known';
    END IF;
    IF seen.request_id_header IS NULL THEN
        RETURN 'no_request_id';
    END IF;
    IF seen.effective = 'in_flight' THEN
        RETURN 'in_flight';
    END IF;
    INSERT INTO core_memory.call_resolutions AS x
        (workspace_id, seq, call_id, finding, evidence, reference, actor, resolved_at)
    VALUES (in_workspace, core_memory.take_seq(in_workspace, 1), target,
            new_finding, new_evidence, new_reference, new_actor, clock_timestamp());
    RETURN 'resolved';
END
$$;

REVOKE ALL ON FUNCTION core_memory.resolve_call(
    text, uuid, text, bytea, text, integer, text, text, text, text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION core_memory.resolve_call(
    text, uuid, text, bytea, text, integer, text, text, text, text) TO core_memory_governor;
