-- Tenant-bound atomic publication of a data snapshot (e.g. bulk load) fenced
-- on both the table's pinned definition version and its expected Iceberg
-- metadata location in one PostgreSQL transaction.
--
-- Tenant sessions have no direct access to iceberg_catalog; this definer
-- derives the physical namespace from wyrd.current_tenant() alone, requires
-- the table to be registered for that tenant, checks that the table's current
-- definition version in iceberg_table_versions matches p_table_version for
-- p_table_uuid, and atomically swaps metadata_location from p_expected_location
-- to p_published_location.
--
-- Returns false, changing nothing, when the table identity/version no longer
-- matches or the metadata pointer has moved concurrently (including after a
-- definition-only alter_table that preserves snapshot_id/schema_id/spec_id).
CREATE OR REPLACE FUNCTION vala.bifrost_publish_table_snapshot(
    p_namespace_name text,
    p_table_name text,
    p_table_uuid text,
    p_table_version bigint,
    p_expected_location text,
    p_published_location text
) RETURNS boolean
LANGUAGE plpgsql
VOLATILE
SECURITY DEFINER
SET search_path = ''
AS $$
DECLARE
    v_tenant uuid := wyrd.current_tenant();
    v_namespace text;
    v_current bigint;
BEGIN
    IF v_tenant IS NULL
       OR p_namespace_name IS NULL
       OR p_namespace_name !~ '^bifrost\.[^.]+$'
       OR p_table_name IS NULL
       OR p_table_name = ''
       OR p_table_uuid IS NULL
       OR p_table_version IS NULL
       OR p_table_version < 1
       OR p_expected_location IS NULL
       OR p_published_location IS NULL
       OR pg_catalog.regexp_replace(p_published_location, '/[^/]*$', '')
          IS DISTINCT FROM pg_catalog.regexp_replace(p_expected_location, '/[^/]*$', '') THEN
        RAISE EXCEPTION 'invalid Bifrost table snapshot publication'
            USING ERRCODE = 'invalid_parameter_value';
    END IF;
    IF NOT EXISTS (
        SELECT 1
          FROM vala.bifrost_table_maintenance_authority
         WHERE data_tenant_id = v_tenant
           AND catalog_name = 'wyrd-redux'
           AND namespace_name = p_namespace_name
           AND table_name = p_table_name
    ) THEN
        RAISE EXCEPTION 'Bifrost table is not registered for this tenant'
            USING ERRCODE = 'no_data_found';
    END IF;
    v_namespace := 'bifrost.tenants.' || v_tenant::text || '.' || pg_catalog.substr(p_namespace_name, 9);

    SELECT pg_catalog.max(table_version)
      INTO v_current
      FROM iceberg_catalog.iceberg_table_versions
     WHERE catalog_name = 'wyrd-redux'
       AND table_namespace = v_namespace
       AND table_name = p_table_name
       AND table_uuid = p_table_uuid;
    IF v_current IS NULL OR v_current <> p_table_version THEN
        RETURN false;
    END IF;

    UPDATE iceberg_catalog.iceberg_tables
       SET metadata_location = p_published_location,
           previous_metadata_location = p_expected_location
     WHERE catalog_name = 'wyrd-redux'
       AND table_namespace = v_namespace
       AND table_name = p_table_name
       AND (iceberg_type = 'TABLE' OR iceberg_type IS NULL)
       AND metadata_location = p_expected_location;
    IF NOT FOUND THEN
        RETURN false;
    END IF;
    RETURN true;
END
$$;
