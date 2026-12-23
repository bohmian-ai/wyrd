-- An index of actual registered rule invocations. The full result remains in
-- Bifrost. The occurrence key makes a repeated delivery idempotent.
CREATE TABLE wyrd.requirement_history (
    data_tenant_id UUID NOT NULL REFERENCES platform.tenants(data_tenant_id),
    execution_id UUID NOT NULL,
    result_id UUID NOT NULL,
    rule_uid UUID NOT NULL,
    subject_uid UUID,
    verifier_uid UUID NOT NULL,
    block_id TEXT NOT NULL,
    item_index BIGINT NOT NULL CHECK (item_index >= -1),
    iteration_index BIGINT NOT NULL CHECK (iteration_index >= -1),
    entry JSONB NOT NULL CHECK (jsonb_typeof(entry) = 'object'),
    PRIMARY KEY (data_tenant_id, execution_id, block_id, item_index, iteration_index),
    FOREIGN KEY (data_tenant_id, rule_uid) REFERENCES wyrd.cards(data_tenant_id, card_uid),
    FOREIGN KEY (data_tenant_id, subject_uid) REFERENCES wyrd.cards(data_tenant_id, card_uid),
    FOREIGN KEY (data_tenant_id, verifier_uid) REFERENCES wyrd.cards(data_tenant_id, card_uid)
);

CREATE INDEX requirement_history_rule_page ON wyrd.requirement_history
    (data_tenant_id, rule_uid, execution_id, block_id, item_index, iteration_index);
CREATE INDEX requirement_history_subject_page ON wyrd.requirement_history
    (data_tenant_id, rule_uid, subject_uid, execution_id, block_id, item_index, iteration_index);

ALTER TABLE wyrd.requirement_history ENABLE ROW LEVEL SECURITY;
ALTER TABLE wyrd.requirement_history FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON wyrd.requirement_history
    USING (data_tenant_id = wyrd.current_tenant())
    WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON wyrd.requirement_history TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());
