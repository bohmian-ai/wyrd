-- Gateway batch metadata projection and batch row invalidation.
--
-- A stored provider batch object keeps only `id`, which equals the bound
-- `upstream_batch_id`, and `object`, `status`, `input_file_id`,
-- `output_file_id` and `error_file_id` as strings or nulls: what listing and
-- file routing read. Request counts, usage, errors, metadata and provider
-- extensions are never stored. Existing objects are reduced to that
-- projection, pending rows stay NULL, and a CHECK refuses any other shape, so
-- no writer can store more.
--
-- Servers cache batch and batch input file rows and list pages per tenant;
-- every write to either table notifies the snapshot channel with the tenant,
-- as the other snapshot tables do.

CREATE FUNCTION wyrd.gateway_batch_projection(batch JSONB, upstream TEXT) RETURNS JSONB
LANGUAGE sql
IMMUTABLE
SET search_path = ''
AS $$
    SELECT COALESCE(
               (SELECT pg_catalog.jsonb_object_agg(member.key, member.value)
                  FROM pg_catalog.jsonb_each(batch) AS member
                 WHERE pg_catalog.jsonb_typeof(batch) = 'object'
                   AND member.key IN ('object', 'status', 'input_file_id',
                                      'output_file_id', 'error_file_id')
                   AND pg_catalog.jsonb_typeof(member.value) IN ('string', 'null')),
               '{}'::jsonb)
           || pg_catalog.jsonb_build_object('id', upstream)
$$;

UPDATE wyrd.gateway_batches
   SET batch = wyrd.gateway_batch_projection(batch, upstream_batch_id)
 WHERE batch IS NOT NULL;

ALTER TABLE wyrd.gateway_batches
    ADD CONSTRAINT gateway_batches_batch_projection
    CHECK (batch IS NULL OR batch = wyrd.gateway_batch_projection(batch, upstream_batch_id));

CREATE TRIGGER gateway_batches_notify_snapshot
    AFTER INSERT OR UPDATE OR DELETE ON wyrd.gateway_batches
    FOR EACH ROW EXECUTE FUNCTION wyrd.notify_gateway_snapshot();

CREATE TRIGGER gateway_batch_files_notify_snapshot
    AFTER INSERT OR UPDATE OR DELETE ON wyrd.gateway_batch_files
    FOR EACH ROW EXECUTE FUNCTION wyrd.notify_gateway_snapshot();
