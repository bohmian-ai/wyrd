-- Active registrations of one tenant in name order.
--
-- The tenant's table-expiration listing pages through active registrations
-- by name; this index lets each page seek to its cursor and skip
-- deprecated and quarantined registrations instead of filtering them.

CREATE INDEX bifrost_tables_active_fqn_idx
    ON vala.bifrost_tables (data_tenant_id, fqn) WHERE status = 'active';
