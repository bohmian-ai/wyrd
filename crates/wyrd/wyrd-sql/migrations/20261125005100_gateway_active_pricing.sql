-- Active tenant pricing versions, newest first per model.
--
-- Inactive versions are retained indefinitely, so the administration views'
-- in-force lookup per model, their override marker, and the workspace
-- currency read (any one active version) would otherwise walk retained
-- history. This partial index holds only active versions; history pages use
-- the existing (data_tenant_id, deployment, model, effective_at) unique key.
CREATE INDEX gateway_model_pricing_active_idx
    ON wyrd.gateway_model_pricing (data_tenant_id, deployment, model, effective_at DESC)
    WHERE active;
