-- An inbound related-Cards page lists the Cards referencing one target in
-- (kind, name, version, UID) order. Each edge keeps its source Card's
-- identity beside the source UID, so a page is one range of
-- `card_relationships_inbound_page` read in page order with no sort, however
-- many Cards reference the target. A Card UID's kind, name and version never
-- change, so the copy cannot go stale.
ALTER TABLE wyrd.card_relationships
    ADD COLUMN source_kind TEXT,
    ADD COLUMN source_name TEXT,
    ADD COLUMN source_version TEXT;

UPDATE wyrd.card_relationships relationship
   SET source_kind = source.kind,
       source_name = source.name,
       source_version = source.version
  FROM wyrd.cards source
 WHERE source.data_tenant_id = relationship.data_tenant_id
   AND source.card_uid = relationship.card_uid;

ALTER TABLE wyrd.card_relationships
    ALTER COLUMN source_kind SET NOT NULL,
    ALTER COLUMN source_name SET NOT NULL,
    ALTER COLUMN source_version SET NOT NULL;

CREATE INDEX card_relationships_inbound_page
    ON wyrd.card_relationships
       (data_tenant_id, target_uid, source_kind, source_name, source_version, card_uid);

-- The new index leads with (data_tenant_id, target_uid), so it serves every
-- read the target index served, including the delete-time inbound check.
DROP INDEX wyrd.card_relationships_target_idx;
