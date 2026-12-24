-- Active registrations of one tenant ordered newest-updated first.
--
-- Boot priming discovers each tenant's most recently published or updated
-- active tables in one index scan without scanning all registrations, sorting,
-- or issuing per-table receipt probes.

CREATE INDEX bifrost_tables_active_updated_idx
    ON vala.bifrost_tables (data_tenant_id, updated_at DESC, fqn)
    WHERE status = 'active';
