-- Core Memory engine schema, version 6: what a source revised.
--
-- A source can say that an event is a new version of another: by naming it
-- in `structure.revision_of`, or by sending an editable record again with
-- new content. Until now that was only something a judge was shown, and
-- nothing but a judge's arrow ended the earlier version. A judge is shown a
-- few chunks of it and may end two beads with one statement, so a long
-- document's earlier versions stayed current, each taking a place in an
-- answer beside the version that replaced it.
--
-- The source's own statement is now kept and acted on. It is not a
-- relationship: no model reads anything, and nothing is taken from the
-- text. A judge still decides how any two memories relate, and a revision
-- said only in words is still a judge's to read.
--
--   revisions      one row for each event a later event of its source
--                  replaced. IDs only.
--   revised_beads  for a host that reads the tables in place: every live
--                  bead whose event was revised, the event that revised it
--                  and the bead that stands in its place.
--
-- A row is written in the transaction that admits the revising event, for
-- each live event of the same scope that it names and that nothing has
-- revised yet: the event its `revision_of` names (every revision of that
-- object, or the one revision named), and for an edit of an editable
-- record, the versions before it. An event that names something not stored
-- revises nothing, then or later.
--
-- An event is revised at most once, so the versions of an object are a
-- chain that never branches, as a judge's chains are. A row is never
-- changed or deleted. Erasing either event leaves it: it holds two IDs, so
-- an earlier version does not become current again when the version that
-- replaced it is erased.
--
-- bead_state is unchanged, and reads the tables it read: its `current`
-- says what a judge's arrows say. A host that wants the source's revisions
-- too joins revised_beads to it, and grants its roles revisions and chunks
-- as well as beads.

CREATE TABLE core_memory.revisions (
    workspace_id text NOT NULL REFERENCES core_memory.workspaces,
    seq bigint NOT NULL CHECK (seq > 0),
    scope text NOT NULL REFERENCES core_memory.scopes,
    -- The later version, whose source said what it replaces.
    event_id uuid NOT NULL REFERENCES core_memory.events,
    -- The version it replaced.
    revises uuid NOT NULL REFERENCES core_memory.events,
    created_at timestamptz NOT NULL,
    PRIMARY KEY (workspace_id, seq),
    -- An event is revised at most once.
    UNIQUE (revises),
    CHECK (event_id <> revises)
);

CREATE INDEX revisions_event_idx ON core_memory.revisions (event_id);

-- A row joins two live events of its own scope and workspace, and the
-- later of them is the one that revises.
CREATE FUNCTION core_memory.revisions_keep_their_shape() RETURNS trigger
LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp
AS $$
BEGIN
    IF (SELECT pg_catalog.count(*)
          FROM core_memory.events AS e
         WHERE e.event_id IN (NEW.event_id, NEW.revises)
           AND e.state = 'live'
           AND e.scope = NEW.scope
           AND e.workspace_id = NEW.workspace_id) = 2
       AND (SELECT a.seq > b.seq
              FROM core_memory.events AS a, core_memory.events AS b
             WHERE a.event_id = NEW.event_id AND b.event_id = NEW.revises)
    THEN
        RETURN NEW;
    END IF;
    RAISE EXCEPTION 'core_memory.revisions takes a row only for two live events of one scope, the later revising the earlier'
        USING ERRCODE = 'restrict_violation';
END
$$;

REVOKE ALL ON FUNCTION core_memory.revisions_keep_their_shape() FROM PUBLIC;

CREATE TRIGGER revisions_fixed BEFORE UPDATE OR DELETE ON core_memory.revisions
    FOR EACH ROW EXECUTE FUNCTION core_memory.refuse_change();
CREATE TRIGGER revisions_shape BEFORE INSERT ON core_memory.revisions
    FOR EACH ROW EXECUTE FUNCTION core_memory.revisions_keep_their_shape();
CREATE TRIGGER revisions_no_truncate BEFORE TRUNCATE ON core_memory.revisions
    FOR EACH STATEMENT EXECUTE FUNCTION core_memory.refuse_change();

GRANT SELECT, INSERT ON core_memory.revisions TO core_memory_engine;
ALTER TABLE core_memory.revisions ENABLE ROW LEVEL SECURITY;
CREATE POLICY engine ON core_memory.revisions TO core_memory_engine
    USING (true) WITH CHECK (true);

-- The bead that stands in the place of a revised one is the chunk of the
-- new version with the same number, or its first where it has no such
-- chunk. It is given whatever has become of it, as bead_state gives the
-- bead whose arrow ended one.
CREATE VIEW core_memory.revised_beads WITH (security_invoker = true) AS
SELECT b.workspace_id,
       r.seq,
       b.bead_id,
       b.scope,
       r.event_id AS revised_by,
       (SELECT n.bead_id
          FROM core_memory.beads AS n
          LEFT JOIN core_memory.chunks AS nc ON nc.chunk_id = n.chunk_id
          LEFT JOIN core_memory.chunks AS oc ON oc.chunk_id = b.chunk_id
         WHERE n.event_id = r.event_id AND n.kind IN ('chunk', 'tool')
         ORDER BY (nc.ordinal IS NOT DISTINCT FROM oc.ordinal) DESC, n.seq
         LIMIT 1) AS stands_in
  FROM core_memory.beads AS b
  JOIN core_memory.revisions AS r ON r.revises = b.event_id
 WHERE b.state = 'live';

REVOKE ALL ON core_memory.revised_beads FROM PUBLIC;

-- What the stored events already say. Every live event is read in the
-- order it was admitted, and revises what it would have revised had this
-- version admitted it: the live events of its scope that it names, that
-- came before it and that nothing has revised yet. The rows are numbered
-- now, from each workspace's counter, so a reader that pages by seq meets
-- them after everything it has read.
DO $$
DECLARE
    later record;
    earlier record;
BEGIN
    FOR later IN
        SELECT e.workspace_id, e.scope, e.event_id, e.seq, e.source_ns, e.external_id,
               e.engine_assigned_revision AS edit,
               e.info #> '{structure,revision_of}' AS named
          FROM core_memory.events AS e
         WHERE e.state = 'live'
           AND (e.engine_assigned_revision
                OR pg_catalog.jsonb_typeof(e.info #> '{structure,revision_of}') = 'object')
         ORDER BY e.workspace_id, e.seq
    LOOP
        PERFORM core_memory.lock_workspace(later.workspace_id);
        FOR earlier IN
            SELECT o.event_id
              FROM core_memory.events AS o
             WHERE o.scope = later.scope AND o.state = 'live'
               AND o.seq < later.seq
               AND ((later.edit
                     AND o.source_ns = later.source_ns
                     AND o.external_id = later.external_id)
                    OR (later.named IS NOT NULL
                        AND o.source_ns = coalesce(later.named ->> 'source_ns', later.source_ns)
                        AND o.external_id = later.named ->> 'external_id'
                        AND (later.named ->> 'revision' IS NULL
                             OR o.revision = later.named ->> 'revision')))
               AND NOT EXISTS (SELECT 1 FROM core_memory.revisions AS r
                                WHERE r.revises = o.event_id)
             ORDER BY o.seq
        LOOP
            INSERT INTO core_memory.revisions
                (workspace_id, seq, scope, event_id, revises, created_at)
            VALUES (later.workspace_id, core_memory.take_seq(later.workspace_id, 1),
                    later.scope, later.event_id, earlier.event_id, pg_catalog.now());
        END LOOP;
    END LOOP;
END
$$;
