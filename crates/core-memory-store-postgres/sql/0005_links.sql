-- Core Memory engine schema, version 5: a view of what a judge related,
-- read from either end.
--
-- An edge is stored once, from one bead to another, under an arrow of the
-- directory. An arrow points the way its forward name reads, which is not
-- the way time runs: "A causes B" points from the earlier statement to
-- the later, and "A replaces B" from the later to the earlier. A reader
-- that starts from one bead and asks what is related to it would have to
-- look at both ends of every edge and know each arrow's two names.
--
--   links  every edge, once for each of its two beads: the bead, the bead
--          at the other end, and the relationship worded as it reads from
--          this bead. For the edge "A replaces B" there is a row for A
--          that says "replaces" and a row for B that says "is replaced
--          by". An arrow without a direction says the same from both.
--
-- A link is shown while both of its beads are live. The edge of an erased
-- bead stays in `edges`, as IDs, so that what the bead replaced does not
-- become current again; `bead_state` says that. A link to it would lead
-- to no text, so the view leaves it out.
--
-- Like the views of migration 3, this one runs with the rights of the
-- role that reads it (security_invoker). A reader needs SELECT on the
-- view and on `edges`, `arrows` and `beads`, and a policy on each. Its
-- own policy on `beads` therefore decides which links it sees: a link
-- whose other bead it may not read is not shown, so the view never tells
-- a reader that a bead it cannot read exists or how it relates.
--
-- Nothing is granted here, to PUBLIC or to the engine's roles. Any host,
-- or anyone who runs the engine with no host at all, grants what it reads
-- to its own roles.

CREATE VIEW core_memory.links WITH (security_invoker = true) AS
SELECT e.workspace_id,
       e.seq,
       e.from_bead AS bead_id,
       e.to_bead AS other_bead,
       e.arrow,
       e.edge_type,
       a.forward AS says,
       true AS outward
  FROM core_memory.edges AS e
  JOIN core_memory.arrows AS a ON a.arrow = e.arrow
  JOIN core_memory.beads AS f ON f.bead_id = e.from_bead AND f.state = 'live'
  JOIN core_memory.beads AS t ON t.bead_id = e.to_bead AND t.state = 'live'
UNION ALL
SELECT e.workspace_id,
       e.seq,
       e.to_bead,
       e.from_bead,
       e.arrow,
       e.edge_type,
       COALESCE(a.inverse_name, a.forward),
       false
  FROM core_memory.edges AS e
  JOIN core_memory.arrows AS a ON a.arrow = e.arrow
  JOIN core_memory.beads AS f ON f.bead_id = e.from_bead AND f.state = 'live'
  JOIN core_memory.beads AS t ON t.bead_id = e.to_bead AND t.state = 'live';

REVOKE ALL ON core_memory.links FROM PUBLIC;
