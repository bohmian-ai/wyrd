# Wyrd Changes

Wyrd keeps a complete tracked packet while a change is active and one compact
record after it is complete. The normative workflow is
[`spec-driven-development.md`](spec-driven-development.md).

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

Use `$wyrd-design` to [classify scope](spec-driven-development.md#change-artifact-lifecycle).
A single change needs no initiative. Link shared decisions and defer future
features. A roadmap does not authorize implementation. A paused packet does
not establish completion.

`$wyrd-spec` records one change for human approval. `$wyrd-plan` defines
small independently testable tasks. Use [`$wyrd-deliver`](../.agents/skills/wyrd-deliver/SKILL.md)
to start or resume the [delivery sequence](spec-driven-development.md#delivery-sequence)
for a change or named tasks. One `$wyrd-implement` writer owns the slice,
evidence and fixes. Independent `$wyrd-task-review` runs locally before push.
The coordinator records the verdict, enforces the two-repair limit and
handles authorized Git and PR operations.
`$wyrd-change-review` checks the immutable integration, combining review for
a single task where eligible. Existing approved packets retain their explicit
requirements and can use their existing review locations.

A final `PASS` verdict automatically invokes `$wyrd-complete`. Completion writes
the compact record, verifies that lasting behavior is already represented by
the owning architecture or product documentation, and removes the active
packet. The completed record is historical context; current architecture,
contracts, code, and tests remain authoritative.
