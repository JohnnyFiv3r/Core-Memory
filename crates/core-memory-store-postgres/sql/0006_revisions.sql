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
-- Which events a source's statement replaces:
--
--   - An event whose `revision_of` names a revision replaces that revision.
--     One that names an object replaces every revision of it.
--   - A version of an editable record replaces the versions before it.
--   - Between two revisions of one object, where the statement does not
--     say which is the newer, the later replaces the earlier: later by the
--     time the events are ordered by, and then by arrival. That is every
--     pair of versions of an editable record, and a revision that names its
--     own object without naming a revision of it. An older version that
--     arrives late never ends a newer one.
--
-- A statement holds whenever both events are stored, whichever arrived
-- first. The row is written in the transaction that admits the second of
-- them, so the events of an object may arrive in any order and the same
-- ones end up replaced. An event that names something never stored
-- replaces nothing.
--
-- An event is replaced at most once, and never by an event it replaced
-- itself, directly or through others, so the versions of an object are
-- chains that neither branch nor loop, as a judge's chains are. A row is
-- never changed or deleted. Erasing either event leaves it: it holds two
-- IDs, so an earlier version does not become current again when the
-- version that replaced it is erased.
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

-- Finds the events that name an object as what they revise, for an event
-- that arrives after one that names it. The name is what a source said,
-- so the planner keeps no sample of it.
CREATE INDEX events_revision_of_idx ON core_memory.events
    (scope, (info #>> '{structure,revision_of,external_id}'))
    WHERE state = 'live' AND info #> '{structure,revision_of}' IS NOT NULL;
ALTER INDEX core_memory.events_revision_of_idx ALTER COLUMN 2 SET STATISTICS 0;

-- The edits of each editable record in the order of their time, so that an
-- edit finds the version before it and the one after it without reading
-- every version: a record edited a hundred thousand times admits its next
-- edit as fast as its second.
--
-- The record is named by one value, its source and its ID with a character
-- between them that neither may hold, so that this is the only index a
-- query written that way can use. With the planner keeping no sample of
-- what a source said, it would otherwise read every version of the record
-- through events_key_idx and sort them.
CREATE INDEX events_edits_idx ON core_memory.events
    (scope, (source_ns || E'\x1F' || external_id), time_at, seq)
    WHERE state = 'live' AND engine_assigned_revision;
ALTER INDEX core_memory.events_edits_idx ALTER COLUMN 2 SET STATISTICS 0;

-- A row joins two live events of its own scope and workspace. Either may
-- have arrived first.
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
    THEN
        RETURN NEW;
    END IF;
    RAISE EXCEPTION 'core_memory.revisions takes a row only for two live events of one scope'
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

-- What the stored events already say, by the same rule. The pairs are
-- worked out first and numbered afterwards, each workspace's in one step
-- from its counter, so a reader that pages by seq meets them after
-- everything it has read, and a large store is not numbered row by row.
CREATE TEMPORARY TABLE cm_revisions_found (
    ord bigint GENERATED ALWAYS AS IDENTITY,
    workspace_id text NOT NULL,
    scope text NOT NULL,
    event_id uuid NOT NULL,
    revises uuid NOT NULL PRIMARY KEY
) ON COMMIT DROP;
CREATE INDEX ON cm_revisions_found (event_id);

-- The versions of each editable record, each replaced by the next in time:
-- its first version and the edits the engine named. A record is editable if
-- the engine named one of its revisions.
INSERT INTO cm_revisions_found (workspace_id, scope, event_id, revises)
SELECT v.workspace_id, v.scope, v.next_version, v.event_id
  FROM (SELECT e.workspace_id, e.scope, e.event_id, e.seq,
               pg_catalog.lead(e.event_id) OVER versions AS next_version
          FROM (SELECT DISTINCT a.scope, a.source_ns, a.external_id
                  FROM core_memory.events AS a
                 WHERE a.state = 'live' AND a.engine_assigned_revision) AS record
          JOIN core_memory.events AS e
            ON e.scope = record.scope AND e.source_ns = record.source_ns
           AND e.external_id = record.external_id AND e.state = 'live'
           AND (e.revision IS NULL OR e.engine_assigned_revision)
        WINDOW versions AS (PARTITION BY e.scope, e.source_ns, e.external_id
                            ORDER BY e.time_at, e.seq)) AS v
 WHERE v.next_version IS NOT NULL
 ORDER BY v.workspace_id, v.seq;

-- What each event names, in the order the events were admitted.
DO $$
DECLARE
    later record;
    earlier record;
BEGIN
    FOR later IN
        SELECT e.workspace_id, e.scope, e.event_id, e.seq, e.time_at, e.source_ns,
               e.external_id, e.revision,
               e.info #>> '{structure,revision_of,external_id}' AS named_id,
               coalesce(e.info #>> '{structure,revision_of,source_ns}', e.source_ns) AS named_ns,
               e.info #>> '{structure,revision_of,revision}' AS named_revision
          FROM core_memory.events AS e
         WHERE e.state = 'live' AND e.info #> '{structure,revision_of}' IS NOT NULL
         ORDER BY e.workspace_id, e.seq
    LOOP
        CONTINUE WHEN later.named_id IS NULL;
        FOR earlier IN
            SELECT o.event_id
              FROM core_memory.events AS o
             WHERE o.scope = later.scope AND o.state = 'live'
               AND o.event_id <> later.event_id
               AND o.source_ns = later.named_ns
               AND o.external_id = later.named_id
               AND (later.named_revision IS NULL OR o.revision = later.named_revision)
               -- Of its own object, unless it names the revision, it
               -- replaces only what is older.
               AND (NOT (o.source_ns = later.source_ns
                         AND o.external_id = later.external_id)
                    OR later.named_revision IS NOT NULL
                    OR (o.time_at, o.seq) < (later.time_at, later.seq))
               AND NOT EXISTS (SELECT 1 FROM cm_revisions_found AS f
                                WHERE f.revises = o.event_id)
               -- Never by an event it replaced itself, through any number
               -- of others.
               AND NOT EXISTS (
                   WITH RECURSIVE up (e) AS (
                       SELECT f.event_id FROM cm_revisions_found AS f
                        WHERE f.revises = later.event_id
                     UNION
                       SELECT f.event_id FROM up
                         JOIN cm_revisions_found AS f ON f.revises = up.e)
                   SELECT 1 FROM up WHERE up.e = o.event_id)
             ORDER BY o.seq
        LOOP
            INSERT INTO cm_revisions_found (workspace_id, scope, event_id, revises)
            VALUES (later.workspace_id, later.scope, later.event_id, earlier.event_id);
        END LOOP;
    END LOOP;
END
$$;

DO $$
DECLARE
    found record;
    first_seq bigint;
BEGIN
    FOR found IN
        SELECT f.workspace_id, pg_catalog.count(*)::integer AS rows
          FROM cm_revisions_found AS f
         GROUP BY f.workspace_id
         ORDER BY f.workspace_id
    LOOP
        PERFORM core_memory.lock_workspace(found.workspace_id);
        first_seq := core_memory.take_seq(found.workspace_id, found.rows);
        INSERT INTO core_memory.revisions
            (workspace_id, seq, scope, event_id, revises, created_at)
        SELECT f.workspace_id,
               first_seq - 1 + pg_catalog.row_number() OVER (ORDER BY f.ord),
               f.scope, f.event_id, f.revises, pg_catalog.now()
          FROM cm_revisions_found AS f
         WHERE f.workspace_id = found.workspace_id
         ORDER BY f.ord;
    END LOOP;
END
$$;

DROP TABLE cm_revisions_found;
