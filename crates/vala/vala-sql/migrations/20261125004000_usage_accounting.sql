-- Deployment accounting rollout cutoff and Scribe ingress completeness
-- watermark on vala.cluster_nodes.
--
-- Scribe emits metered hourly ingress summaries directly to
-- bifrost.system.usage_hourly under a deterministic batch identity before
-- retiring StagedHotSourceRecordV1; no PostgreSQL usage queue tables exist.

-- Instant this deployment began counting. Earlier intake is unavailable,
-- never zero; staged records from before it contribute no backfill.
CREATE TABLE vala.usage_accounting (
    singleton        boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    accounting_start timestamptz NOT NULL DEFAULT statement_timestamp()
);
INSERT INTO vala.usage_accounting DEFAULT VALUES;

ALTER TABLE vala.usage_accounting ENABLE ROW LEVEL SECURITY;
ALTER TABLE vala.usage_accounting FORCE ROW LEVEL SECURITY;
CREATE POLICY operator_access ON vala.usage_accounting TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());

-- Oldest unemitted usage instant on each active Scribe node (NULL when caught
-- up through now); updated on the node's heartbeat for ingress finality.
ALTER TABLE vala.cluster_nodes
    ADD COLUMN oldest_unemitted_usage_at timestamptz;
