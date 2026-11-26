-- Per-server Gateway budget spend totals (UI refresh specification,
-- revision 5, REQ-018).
--
-- Postgres holds coordination metadata, never calls. Each wyrd-server process
-- persists one absolute spend total per budget subject and period under its
-- random server identity; a retried or uncertain write replaces that total,
-- and no server overwrites another's. Per-call cost lives in Bifrost.
--
-- This replaces the call-linked reservation ledger. The cutover is drained,
-- not mixed-writer: stop admission on the previous release, let its tracked
-- work finish and its usage flush, apply this migration, then start servers
-- of this release. Unfinished budget periods are folded here under the
-- reserved migration server 00000000-0000-0000-0000-000000000001, which is
-- never a runtime identity, so total spend is preserved across the cutover.

CREATE TABLE wyrd.gateway_usage_spend (
    data_tenant_id  uuid        NOT NULL REFERENCES platform.tenants(data_tenant_id),
    -- The budget's GatewayPolicySubject JSON.
    subject         jsonb       NOT NULL,
    period_start    timestamptz NOT NULL,
    period_end      timestamptz NOT NULL,
    -- Random identity of the contributing server process.
    server_id       uuid        NOT NULL,
    -- Reserved cost of unsettled calls plus actual cost of settled ones.
    spend           numeric     NOT NULL CHECK (spend >= 0),
    PRIMARY KEY (data_tenant_id, subject, period_start, period_end, server_id),
    CHECK (period_start < period_end)
);

ALTER TABLE wyrd.gateway_usage_spend ENABLE ROW LEVEL SECURITY;
ALTER TABLE wyrd.gateway_usage_spend FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON wyrd.gateway_usage_spend
    USING (data_tenant_id = wyrd.current_tenant())
    WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON wyrd.gateway_usage_spend TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());

-- Fold every unfinished period with the old spend rule: settled actual cost,
-- otherwise the full reserved cost.
INSERT INTO wyrd.gateway_usage_spend (
    data_tenant_id, subject, period_start, period_end, server_id, spend
)
SELECT c.data_tenant_id,
       c.entry -> 'budget_reservation_created' -> 'subject',
       (c.entry -> 'budget_reservation_created' ->> 'period_start')::timestamptz,
       (c.entry -> 'budget_reservation_created' ->> 'period_end')::timestamptz,
       '00000000-0000-0000-0000-000000000001'::uuid,
       SUM(COALESCE(
           (s.entry -> 'budget_reservation_settled' ->> 'actual_cost')::numeric,
           (c.entry -> 'budget_reservation_created' ->> 'reserved_cost')::numeric
       ))
  FROM wyrd.gateway_accounting_entries c
  LEFT JOIN wyrd.gateway_accounting_entries s
    ON s.data_tenant_id = c.data_tenant_id
   AND s.kind = 'budget_reservation_settled'
   AND s.entry -> 'budget_reservation_settled' ->> 'reservation_id'
     = c.entry -> 'budget_reservation_created' ->> 'reservation_id'
 WHERE c.kind = 'budget_reservation_created'
   AND (c.entry -> 'budget_reservation_created' ->> 'period_end')::timestamptz
       > statement_timestamp()
 GROUP BY 1, 2, 3, 4;

DROP FUNCTION wyrd.gateway_admit(uuid, uuid, timestamptz, timestamptz, timestamptz, jsonb, jsonb);
DROP FUNCTION wyrd.gateway_settle(uuid, uuid, timestamptz, timestamptz, timestamptz, jsonb, jsonb, boolean);
DROP TABLE wyrd.gateway_accounting_entries;
