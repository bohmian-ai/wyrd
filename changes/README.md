# Wyrd Changes

Start with the [outcome and the existing owner](spec-driven-development.md#design-to-observable-proof).
For an explicit, bounded request with settled decisions, follow
[implementation execution](implementation-execution.md#change-contract).
For a planned change, keep one active packet from agreement to integration.
The [shared workflow](spec-driven-development.md) governs both paths.

```text
changes/
|-- initiatives/<slug>/       shared direction for multi-change work
|   |-- design.md
|   `-- roadmap.md
|-- active/<slug>/            one selected change
|   |-- design/notes.md
|   |-- spec.md
|   |-- tasks/
|   `-- review.md
|-- inactive/<slug>/          paused or retired packets
`-- completed/<year>/<slug>.md
```

Use [scope classification](spec-driven-development.md#change-artifact-lifecycle)
to find the packet that owns the outcome. `$wyrd-design` settles that outcome.
`$wyrd-spec` records it for human approval. `$wyrd-plan` covers the approved
spec with tasks, normally one PR per task.

[`$wyrd-deliver`](../.agents/skills/wyrd-deliver/SKILL.md) coordinates the
[delivery sequence](spec-driven-development.md#delivery-sequence) for the
whole packet unless you name a subset. Keep the packet on `main` between
merges. After all tasks land, `$wyrd-change-review` confirms the integrated
outcome on `main`, reusing the independent reviews and valid evidence.

A final `PASS` verdict automatically invokes `$wyrd-complete`. Completion writes
the compact record, verifies that lasting behavior is already represented by
the owning architecture or product documentation, and removes the active
packet. The completed record is historical context; current architecture,
contracts, code, and tests remain authoritative.
