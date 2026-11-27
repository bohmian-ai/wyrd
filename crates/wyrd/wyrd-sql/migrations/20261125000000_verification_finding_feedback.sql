-- Structured feedback on code review findings (verification-workflow-ui spec
-- revision 11, REQ-027). One current assessment per authenticated principal
-- and exact finding: the execution, its selected result, the report's
-- producer step and fanout item, and the report-local finding ID. It holds
-- no copy of the report or its source, and keeps no edit history.
--
-- Rows are independent of the scheduling queue, so queue cleanup leaves them,
-- and of the principal registry, so an author's deactivation leaves them
-- attributable. They are kept until the tenant is deleted.
CREATE TABLE wyrd.verification_finding_feedback (
    data_tenant_id  UUID        NOT NULL REFERENCES platform.tenants(data_tenant_id),
    id              BIGINT      GENERATED ALWAYS AS IDENTITY,
    execution_id    UUID        NOT NULL,
    result_id       UUID        NOT NULL,
    report_step     TEXT        NOT NULL CHECK (report_step <> ''),
    report_item     INTEGER     CHECK (report_item >= 0),
    finding_id      TEXT        NOT NULL CHECK (finding_id <> '' AND char_length(finding_id) <= 512),
    author_id       UUID        NOT NULL,
    author_kind     TEXT        NOT NULL
        CHECK (author_kind IN ('tenant_admin', 'user', 'service', 'system')),
    delegation      JSONB       NOT NULL DEFAULT '[]'::jsonb CHECK (jsonb_typeof(delegation) = 'array'),
    assessment      TEXT        NOT NULL
        CHECK (assessment IN ('correct', 'incorrect', 'not_actionable')),
    note            TEXT        CHECK (note IS NULL OR char_length(note) <= 2000),
    revision        BIGINT      NOT NULL DEFAULT 1 CHECK (revision > 0),
    created_at      TIMESTAMPTZ NOT NULL DEFAULT statement_timestamp(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT statement_timestamp(),
    PRIMARY KEY (data_tenant_id, id),
    UNIQUE NULLS NOT DISTINCT
        (data_tenant_id, execution_id, result_id, report_step, report_item, finding_id, author_id)
);

ALTER TABLE wyrd.verification_finding_feedback ENABLE ROW LEVEL SECURITY;
ALTER TABLE wyrd.verification_finding_feedback FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON wyrd.verification_finding_feedback
    USING (data_tenant_id = wyrd.current_tenant())
    WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON wyrd.verification_finding_feedback TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());
