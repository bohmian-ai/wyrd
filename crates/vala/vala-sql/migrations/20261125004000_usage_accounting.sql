-- Durable custody of tenant ingress accounting between Scribe publication and
-- the managed bifrost.system.usage_hourly table.
--
-- A publication's metered summary lands in vala.usage_contributions in the
-- same fenced transaction that commits its file-list rows, keyed by the same
-- tenant-qualified publication identity, and only when those rows are freshly
-- inserted, so a replayed publication never contributes twice. The background
-- projector groups pending contributions into an immutable delivery whose id
-- and membership commit before it is sent, sends it as one stable Scribe
-- batch, and on acknowledgement deletes the delivery and its contributions in
-- one transaction. These are transport rows, not accounting history: the
-- usage table is the history.

-- Instant this deployment began counting. Earlier intake is unavailable,
-- never zero; staged records from before it contribute no backfill.
CREATE TABLE vala.usage_accounting (
    singleton        boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    accounting_start timestamptz NOT NULL DEFAULT statement_timestamp()
);
INSERT INTO vala.usage_accounting DEFAULT VALUES;

-- One bounded delivery of one tenant's aggregate usage rows.
CREATE TABLE vala.usage_deliveries (
    data_tenant_id   uuid NOT NULL REFERENCES platform.tenants(data_tenant_id),
    -- Stable Scribe batch id of the delivery; a retry or takeover resends the
    -- identical rows under it and Scribe's batch fence deduplicates them.
    delivery_id      uuid NOT NULL,
    -- The aggregate rows exactly as sent, so a takeover never recomputes them.
    body             jsonb NOT NULL
        CHECK (jsonb_typeof(body) = 'array' AND jsonb_array_length(body) > 0),
    created_at       timestamptz NOT NULL DEFAULT statement_timestamp(),
    -- Postgres-clock lease of the projector replica sending the delivery.
    lease_expires_at timestamptz NOT NULL,
    PRIMARY KEY (data_tenant_id, delivery_id)
);
-- The receipt cleaner protects the receipt of every unresolved delivery.
CREATE UNIQUE INDEX usage_deliveries_id_idx ON vala.usage_deliveries (delivery_id);

-- One publication's metered summary awaiting delivery.
CREATE TABLE vala.usage_contributions (
    data_tenant_id uuid NOT NULL REFERENCES platform.tenants(data_tenant_id),
    node_id        uuid NOT NULL,
    writer_epoch   bigint NOT NULL,
    wal_lsn_min    bigint NOT NULL,
    wal_lsn_max    bigint NOT NULL CHECK (wal_lsn_max >= wal_lsn_min),
    meter_version  smallint NOT NULL CHECK (meter_version > 0),
    -- Sorted hourly/source sums: [{hour_start_micros, source, bytes, rows, objects}].
    entries        jsonb NOT NULL
        CHECK (jsonb_typeof(entries) = 'array' AND jsonb_array_length(entries) > 0),
    published_at   timestamptz NOT NULL DEFAULT statement_timestamp(),
    -- Delivery this contribution is a member of; null while pending.
    delivery_id    uuid,
    PRIMARY KEY (data_tenant_id, node_id, writer_epoch, wal_lsn_min, wal_lsn_max),
    FOREIGN KEY (data_tenant_id, delivery_id)
        REFERENCES vala.usage_deliveries (data_tenant_id, delivery_id)
);
CREATE INDEX usage_contributions_pending_idx
    ON vala.usage_contributions (data_tenant_id, published_at)
    WHERE delivery_id IS NULL;
CREATE INDEX usage_contributions_delivery_idx
    ON vala.usage_contributions (data_tenant_id, delivery_id)
    WHERE delivery_id IS NOT NULL;

-- Latest acknowledged delivery per tenant, which freshness reports.
CREATE TABLE vala.usage_projection_state (
    data_tenant_id    uuid PRIMARY KEY REFERENCES platform.tenants(data_tenant_id),
    last_projected_at timestamptz NOT NULL
);

ALTER TABLE vala.usage_accounting ENABLE ROW LEVEL SECURITY;
ALTER TABLE vala.usage_accounting FORCE ROW LEVEL SECURITY;
CREATE POLICY operator_access ON vala.usage_accounting TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());

ALTER TABLE vala.usage_deliveries ENABLE ROW LEVEL SECURITY;
ALTER TABLE vala.usage_deliveries FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON vala.usage_deliveries
    USING (data_tenant_id = wyrd.current_tenant())
    WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON vala.usage_deliveries TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());

ALTER TABLE vala.usage_contributions ENABLE ROW LEVEL SECURITY;
ALTER TABLE vala.usage_contributions FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON vala.usage_contributions
    USING (data_tenant_id = wyrd.current_tenant())
    WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON vala.usage_contributions TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());

ALTER TABLE vala.usage_projection_state ENABLE ROW LEVEL SECURITY;
ALTER TABLE vala.usage_projection_state FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON vala.usage_projection_state
    USING (data_tenant_id = wyrd.current_tenant())
    WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON vala.usage_projection_state TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());
