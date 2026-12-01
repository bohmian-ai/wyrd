-- Gateway budget spend keyed by target (UI refresh specification, CLOSE-001
-- shared resource policy foundation, REQ-018/019).
--
-- A Gateway budget names a subject, a target (all calls, one deployment, or
-- one model) and a period. Budgets that differ only by target count their
-- covered provider attempts independently, so each server's absolute spend
-- total is kept per subject, target and period. Every row written before
-- budgets carried a target covered all calls.

ALTER TABLE wyrd.gateway_usage_spend
    ADD COLUMN target jsonb NOT NULL DEFAULT '"all"'::jsonb;
ALTER TABLE wyrd.gateway_usage_spend ALTER COLUMN target DROP DEFAULT;

ALTER TABLE wyrd.gateway_usage_spend DROP CONSTRAINT gateway_usage_spend_pkey;
ALTER TABLE wyrd.gateway_usage_spend
    ADD PRIMARY KEY (data_tenant_id, subject, target, period_start, period_end, server_id);
