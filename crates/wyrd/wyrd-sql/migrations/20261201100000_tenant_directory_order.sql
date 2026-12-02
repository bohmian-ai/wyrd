-- The platform workspace directory pages newest first, keyed on
-- (created_at, data_tenant_id) over live rows only, so each page is one
-- index range read rather than a sort of the whole directory.
CREATE INDEX tenants_live_newest_first
    ON platform.tenants (created_at DESC, data_tenant_id DESC)
    WHERE deleted_at IS NULL;
