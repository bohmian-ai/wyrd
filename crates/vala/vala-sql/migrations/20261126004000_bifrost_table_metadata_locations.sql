-- The bound tenant's registered tables with their current catalog pointers,
-- in one statement.
--
-- Storage measurement needs only each table's identity and current metadata
-- pointer, never the hot candidates or publication revisions a query cut
-- reads. This definer joins the tenant's authority rows to the runtime catalog
-- as a set on its (catalog_name, table_namespace, table_name) primary key,
-- deriving each physical namespace from wyrd.current_tenant() exactly as
-- vala.oracle_catalog_metadata_location does, so no scalar pointer read runs
-- per table. No tenant, catalog, or physical namespace is accepted from the
-- caller, and only the bound tenant's own pointers are returned. A table
-- without a pointer is returned with a NULL location.
CREATE FUNCTION vala.bifrost_table_metadata_locations()
RETURNS TABLE (
    namespace_name text,
    table_name text,
    metadata_location text
)
LANGUAGE plpgsql
STABLE
SECURITY DEFINER
SET search_path = ''
AS $$
DECLARE
    v_tenant uuid := wyrd.current_tenant();
BEGIN
    IF v_tenant IS NULL THEN
        RETURN;
    END IF;
    RETURN QUERY
    SELECT a.namespace_name, a.table_name, c.metadata_location::text
      FROM vala.bifrost_table_maintenance_authority a
      LEFT JOIN iceberg_catalog.iceberg_tables c
        ON c.catalog_name = 'wyrd-redux'
       AND c.table_namespace = 'bifrost.tenants.' || v_tenant::text || '.'
                               || pg_catalog.substr(a.namespace_name, 9)
       AND c.table_name = a.table_name
       AND (c.iceberg_type = 'TABLE' OR c.iceberg_type IS NULL)
     WHERE a.data_tenant_id = v_tenant
       AND a.catalog_name = 'wyrd-redux'
       AND a.namespace_name ~ '^bifrost\.[^.]+$'
     ORDER BY a.namespace_name, a.table_name;
END
$$;
