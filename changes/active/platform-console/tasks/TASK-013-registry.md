---
id: TASK-013
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [REG-2, WF-1, Q-1, AC-3]
depends_on: [TASK-012]
---

# Inspect an exact Card and its bindings

Use 012’s inventory, version and binding reads in the shared Card view. Extend registry list, exact lookup and `card_file`. Reuse 004’s dashboard execution. Supply version selection and return navigation to 014, 017 and 018.

**[Focused proof](README.md#focused-checks)** — Board and affected `server_registry` reads. Reuse SDK seeds and existing file byte checks. Apply the [Service chart limits](../design/product-reads.md#service-charts).

## Acceptance

1. **REG-2** — Open a seeded Agent from Home or Registry. Follow its exact Verifier from Verify and execution despite a newer version. Check UID, metadata, relationships, deep links and Back.

2. **REG-2, WF-1** — Switch versions with multiple bindings. Compare selected activation, templates and overrides to the registered version. Clear stale selection. Inspect the assigned kind bodies against real source, variables, capabilities and Repository identity.

3. **REG-2** — Open a Model file and compare preview and download bytes and headers. Refuse binary preview, foreign UID and denied linked content under their own permissions.

4. **REG-2, Q-1** — Load pinned and fallback Service charts and enter scoped Verify. Deduplicate visible reads, limit concurrency to four, preserve successful siblings and avoid another Card hydration.
