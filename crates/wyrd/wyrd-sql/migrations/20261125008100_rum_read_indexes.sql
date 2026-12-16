-- Browser RUM read paths: index-backed stack mapping and a permission-filtered
-- application selector.
--
-- Stack mapping reads the newest artifact, live or tombstoned, of each
-- requested (release, minified path) and debug id. The live-only unique
-- indexes cannot serve a read that must also see tombstones, so these
-- history indexes end in the newest-first order the read takes LIMIT 1 of.
CREATE INDEX rum_source_artifacts_path_history_idx
    ON wyrd.rum_source_artifacts
       (data_tenant_id, application_id, release, minified_path, uploaded_at DESC, artifact_id DESC)
    WHERE minified_path IS NOT NULL;
CREATE INDEX rum_source_artifacts_debug_history_idx
    ON wyrd.rum_source_artifacts
       (data_tenant_id, application_id, debug_id, uploaded_at DESC, artifact_id DESC)
    WHERE debug_id IS NOT NULL;

-- A reader scoped to some Service families pages only those families'
-- applications by name.
CREATE INDEX rum_applications_service_idx
    ON wyrd.rum_applications (data_tenant_id, service_name, name);
