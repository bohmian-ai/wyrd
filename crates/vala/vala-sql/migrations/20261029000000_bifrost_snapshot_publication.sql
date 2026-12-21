-- Tenant-bound ordered lock acquisition for atomic snapshot publication.
--
-- Acquires locks in the canonical maintenance-first order before any expiry
-- check or metadata CAS runs:
--   1. `FOR SHARE` on `vala.bifrost_table_maintenance_authority`, which
--      serializes against maintenance's exclusive `FOR NO KEY UPDATE` lock.
--   2. `FOR UPDATE` on `iceberg_catalog.iceberg_tables` for the tenant's
--      physical table row.
--
-- Callers run this statement first and `vala.bifrost_publish_table_snapshot`
-- second in the same transaction so `statement_timestamp()` inside publication
-- reflects fresh PostgreSQL time *after* any lock wait.
CREATE OR REPLACE FUNCTION vala.bifrost_lock_table_snapshot_publication(
    p_namespace_name text,
    p_table_name text
) RETURNS void
LANGUAGE plpgsql
VOLATILE
SECURITY DEFINER
SET search_path = ''
AS $$
DECLARE
    v_tenant uuid := wyrd.current_tenant();
    v_namespace text;
BEGIN
    IF v_tenant IS NULL
       OR p_namespace_name IS NULL
       OR p_namespace_name !~ '^bifrost\.[^.]+$'
       OR p_table_name IS NULL
       OR p_table_name = '' THEN
        RAISE EXCEPTION 'invalid Bifrost table snapshot publication lock'
            USING ERRCODE = 'invalid_parameter_value';
    END IF;

    PERFORM 1
      FROM vala.bifrost_table_maintenance_authority
     WHERE data_tenant_id = v_tenant
       AND catalog_name = 'wyrd-redux'
       AND namespace_name = p_namespace_name
       AND table_name = p_table_name
       FOR SHARE;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'Bifrost table is not registered for this tenant'
            USING ERRCODE = 'no_data_found';
    END IF;

    v_namespace := 'bifrost.tenants.' || v_tenant::text || '.' || pg_catalog.substr(p_namespace_name, 9);

    PERFORM 1
      FROM iceberg_catalog.iceberg_tables
     WHERE catalog_name = 'wyrd-redux'
       AND table_namespace = v_namespace
       AND table_name = p_table_name
       AND (iceberg_type = 'TABLE' OR iceberg_type IS NULL)
       FOR UPDATE;
END
$$;

-- Tenant-bound atomic publication of a data snapshot (e.g. bulk load) fenced
-- on the table's maintenance authority, optional publication deadline, pinned
-- definition version, and expected Iceberg metadata location in one PostgreSQL
-- transaction.
--
-- Tenant sessions have no direct access to iceberg_catalog; this definer
-- derives the physical namespace from wyrd.current_tenant() alone, locks the
-- table's maintenance authority row `FOR SHARE`, evaluates `p_publication_deadline`
-- against fresh `statement_timestamp()`, checks that the table's current
-- definition version in iceberg_table_versions matches p_table_version for
-- p_table_uuid, and atomically swaps metadata_location from p_expected_location
-- to p_published_location.
--
-- Returns:
--   - `'published'` when the metadata pointer was swapped.
--   - `'expired'` when `p_publication_deadline` is non-null and
--     `statement_timestamp() > p_publication_deadline`.
--   - `'conflict'` when the table identity/version no longer matches or the
--     metadata pointer has moved concurrently (including after a
--     definition-only alter_table that preserves snapshot_id/schema_id/spec_id).
CREATE OR REPLACE FUNCTION vala.bifrost_publish_table_snapshot(
    p_namespace_name text,
    p_table_name text,
    p_table_uuid text,
    p_table_version bigint,
    p_expected_location text,
    p_published_location text,
    p_publication_deadline timestamptz DEFAULT NULL
) RETURNS text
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
    PERFORM 1
      FROM vala.bifrost_table_maintenance_authority
     WHERE data_tenant_id = v_tenant
       AND catalog_name = 'wyrd-redux'
       AND namespace_name = p_namespace_name
       AND table_name = p_table_name
       FOR SHARE;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'Bifrost table is not registered for this tenant'
            USING ERRCODE = 'no_data_found';
    END IF;
    IF p_publication_deadline IS NOT NULL
       AND pg_catalog.statement_timestamp() > p_publication_deadline THEN
        RETURN 'expired';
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
        RETURN 'conflict';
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
        RETURN 'conflict';
    END IF;
    RETURN 'published';
END
$$;
