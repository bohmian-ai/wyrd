-- Page one destination's references in listing order. The index held only the
-- destination, so every page sorted all of its references first.
DROP INDEX wyrd.card_destination_references_by_destination;

CREATE INDEX card_destination_references_by_destination
    ON wyrd.card_destination_references
       (data_tenant_id, destination_id, owner_card_uid DESC, reaction_digest DESC);
