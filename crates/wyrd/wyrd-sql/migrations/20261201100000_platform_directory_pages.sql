-- The platform workspace directory pages newest first, keyed on
-- (created_at, data_tenant_id) over live rows only, so each page is one
-- index range read rather than a sort of the whole directory.
CREATE INDEX tenants_live_newest_first
    ON platform.tenants (created_at DESC, data_tenant_id DESC)
    WHERE deleted_at IS NULL;

-- The workspace and administrator directories are read page by page on the
-- operator session. Inlined, `wyrd.operator_session()` is an opaque equality
-- the planner estimates at 0.5% of rows, so it expects a page to need the
-- whole table and sorts it instead of walking the ordering index. As a scalar
-- subquery the session check is evaluated once per statement (an InitPlan),
-- and the page reads the index in order and stops at its limit.
ALTER POLICY operator_access ON platform.tenants
    USING ((SELECT wyrd.operator_session()));
ALTER POLICY operator_access ON platform.principals
    USING ((SELECT wyrd.operator_session()));
