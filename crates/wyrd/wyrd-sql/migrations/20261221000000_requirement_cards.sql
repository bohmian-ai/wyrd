-- Expand the closed Card catalog without changing existing rows.
ALTER TABLE wyrd.cards DROP CONSTRAINT cards_kind_check;
ALTER TABLE wyrd.cards ADD CONSTRAINT cards_kind_check CHECK (
    kind IN (
        'Data','Model','Experiment','Prompt','Agent','Workflow','Verifier',
        'Service','Policy','Mcp','Audit','Artifact','Trigger','Operator','Source','External',
        'Repository','Requirement','RequirementSet'
    )
);
