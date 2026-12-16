-- Household collections (src/routes/collections.rs). Collections were private
-- to the member who made them; now every member lists and opens every one,
-- and only its maker (collections.sub, kept as before) or an admin renames,
-- deletes or changes its titles. A name therefore names one collection across
-- the household, compared without case. A deleted member's collections stay
-- (account deletion never touched them) and admins still edit them.
--
-- Rows made under the old rule may share a name across members: every one
-- after the first (by id) gets " (<id>)" appended, so the index builds and no
-- row or item is lost. The old UNIQUE (sub, name) stays; the new index is
-- stricter.
UPDATE collections SET name = name || ' (' || id || ')'
WHERE EXISTS (
  SELECT 1 FROM collections c
  WHERE c.name = collections.name COLLATE NOCASE AND c.id < collections.id
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_collections_name ON collections (name COLLATE NOCASE);
