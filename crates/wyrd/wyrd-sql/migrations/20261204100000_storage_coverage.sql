-- Proof that the recorded storage inventory is complete.
--
-- A server registers one producer before it can change managed objects and
-- advances covered_through only once every earlier effect is durably recorded.
-- The rows name server incarnations, never tenants, so only the operator
-- session reaches them. A clean shutdown deletes its row; a row whose server
-- stopped reporting is a gap for every workspace it could have written.
CREATE TABLE wyrd.storage_producers (
    producer_id     uuid        PRIMARY KEY,
    registered_at   timestamptz NOT NULL DEFAULT statement_timestamp(),
    covered_through timestamptz NOT NULL DEFAULT statement_timestamp(),
    seen_at         timestamptz NOT NULL DEFAULT statement_timestamp()
);

ALTER TABLE wyrd.storage_producers ENABLE ROW LEVEL SECURITY;
ALTER TABLE wyrd.storage_producers FORCE ROW LEVEL SECURITY;
CREATE POLICY operator_access ON wyrd.storage_producers TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());

-- One tenant's proven storage history. [covered_from, verified_through) is
-- the contiguous interval of whole UTC hours published to
-- bifrost.system.storage_hourly, NULL before the first baseline. A non-null
-- uncertain_from is the first instant that cannot be proven; it ends the
-- interval until a new baseline, and a new row starts uncertain.
CREATE TABLE wyrd.storage_coverage (
    data_tenant_id     uuid        PRIMARY KEY
        REFERENCES platform.tenants(data_tenant_id) ON DELETE CASCADE,
    covered_from       timestamptz,
    verified_through   timestamptz,
    facts_seen_through timestamptz,
    uncertain_from     timestamptz DEFAULT statement_timestamp(),
    uncertain_at       timestamptz DEFAULT statement_timestamp(),
    revision           bigint      NOT NULL DEFAULT 0 CHECK (revision >= 0),
    CHECK ((covered_from IS NULL) = (verified_through IS NULL)),
    CHECK ((covered_from IS NULL) = (facts_seen_through IS NULL)),
    CHECK (verified_through >= covered_from),
    CHECK ((uncertain_from IS NULL) = (uncertain_at IS NULL)),
    CHECK (covered_from IS NOT NULL OR uncertain_from IS NOT NULL)
);

ALTER TABLE wyrd.storage_coverage ENABLE ROW LEVEL SECURITY;
ALTER TABLE wyrd.storage_coverage FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON wyrd.storage_coverage
    USING (data_tenant_id = wyrd.current_tenant())
    WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON wyrd.storage_coverage TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());
