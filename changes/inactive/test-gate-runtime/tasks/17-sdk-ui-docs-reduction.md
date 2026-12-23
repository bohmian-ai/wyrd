---
id: TASK-017
kind: implementation
status: superseded
spec: SPEC-test-gate-runtime
spec_revision: 2
requirements: [REQ-04, REQ-06]
depends_on: []
---

# Reuse equivalent Python, UI and docs test inputs

Use the 41 [expanded groups](../../../initiatives/test-gate-runtime/research/reduction-candidates.csv) in `sdks/wyrd-sdk-python/tests/`, `crates/wyrd/wyrd-server/wyrd-ui/` and `docs/src/`. Apply [the assertion review](../../../initiatives/test-gate-runtime/research/reduction.md#how-to-verify-the-target). Preserve language-specific projections and independent mirrored SDK stories. The excluded language integration groups remain independently named.

## Acceptance

1. **Python developer constructs public values (REQ-06).** Start at `tests/unit/bifrost/test_bifrost.py` under the Python SDK. Check both unset compaction fields on the same default Event configuration and retain separate override outcomes. Across all 29 Python groups, compare exact public values, refusal information and observable Python lifetime behavior. Use top-level pytest tests with labels that identify each differing input. Demonstrate the labeled failure for a wrong observable in each Python family, including either unset field acquiring a value. Keep credential-free unit fixtures and independent negative paths.
2. **Reader uses a rendered example or theme (REQ-04, REQ-06).** In `wyrd-ui/brand/gen-theme.test.mjs`, inspect both generated blocks for every role, root and dark mapping, native scheme and scrollbar values. In the 11 docs groups starting at `docs/src/lib/components/components.test.tsx`, inspect the same prerendered body where equivalent. Retain exact language, title, HTML, button semantics, keyboard and live feedback assertions. For each UI and docs family demonstrate that a broken result, such as a missing role or inaccessible control, fails its own label. Do not change generated output or replace browser proof with markup inspection. Report net counts against the 48 proposed cuts, separately from retained parameters.

Run `mise run py:test:unit`, `mise run py:format:check`, `mise run py:lints`, `mise run py:typecheck`, `mise run ui:check`, `mise run docs:test` and `mise run docs:typecheck`. Consult the corresponding SDK and docs directory guidance and keep their existing runners.
