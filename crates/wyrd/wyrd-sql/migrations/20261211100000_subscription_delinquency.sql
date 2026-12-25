-- What a failed renewal payment does to a subscription, kept on the cycle whose
-- invoice was not paid: its original due time, how far it has gone and which
-- notices administrators were sent. Only an operator session writes it, like
-- the rest of the cycle, and nothing here removes data.

-- CycleDelinquency; NULL unless the cycle's renewal payment was confirmed failed.
ALTER TABLE wyrd.subscription_cycles ADD COLUMN delinquency jsonb;

-- One clock per workspace: a second failure never starts another while one runs.
-- Admission reads it by workspace.
CREATE UNIQUE INDEX subscription_cycles_delinquent
    ON wyrd.subscription_cycles (data_tenant_id)
    WHERE delinquency IS NOT NULL AND delinquency->>'ended' IS NULL;
