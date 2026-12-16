-- Validated revisions of the Gateway price catalog (UI refresh specification,
-- revision 2, REQ-019).
--
-- The server fetches the public genai-prices catalog in the background,
-- validates it, and stores each distinct document once under its SHA-256
-- content revision. The newest revision values new calls for analytics; a
-- tenant's monetary policy pins the revision its budgets value calls with, so
-- a pinned revision stays readable after newer ones arrive. No tenant data is
-- held here, and calls never fetch prices: they read the revision a replica
-- already loaded.
CREATE TABLE platform.gateway_price_catalogs (
    revision    TEXT        PRIMARY KEY CHECK (revision ~ '^[0-9a-f]{64}$'),
    source      TEXT        NOT NULL CHECK (length(source) BETWEEN 1 AND 64),
    document    BYTEA       NOT NULL CHECK (octet_length(document) <= 8388608),
    fetched_at  TIMESTAMPTZ NOT NULL DEFAULT statement_timestamp()
);

CREATE INDEX gateway_price_catalogs_fetched_at
    ON platform.gateway_price_catalogs (fetched_at DESC);

ALTER TABLE platform.gateway_price_catalogs ENABLE ROW LEVEL SECURITY;
ALTER TABLE platform.gateway_price_catalogs FORCE ROW LEVEL SECURITY;
CREATE POLICY operator_access ON platform.gateway_price_catalogs TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());
