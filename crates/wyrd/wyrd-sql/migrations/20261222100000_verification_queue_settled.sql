-- One tenant's settled executions, in the queue's page order. The removal
-- sweep finds tenants and pages through this alone, so work that has not ended
-- costs it nothing.
CREATE INDEX verification_queue_settled
    ON wyrd.verification_queue (data_tenant_id, execution_id)
    WHERE settled_at IS NOT NULL;
