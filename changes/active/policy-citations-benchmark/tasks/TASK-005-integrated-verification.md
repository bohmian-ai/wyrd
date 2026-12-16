---
id: TASK-005
kind: implementation
status: proposed
spec: SPEC-policy-citations-benchmark
spec_revision: 2
requirements: [P1, P2, P3, P4, P5, P6, R1, R2, R3, R4, R5, R6, R7, R8, E1, E2, AP1, AP3, A1, A2, A3, AE1]
depends_on: [TASK-002, TASK-004]
---

# Verify one bound action across shipped surfaces

Use TASK-002’s registered policies and TASK-004’s actual hosted evidence path with the TASK-003 check contract. This task proves their composition under [one Verifier](../design/notes.md#combined-decision). Keep individual compiler and resource tests with their owners. Avoid another orchestration layer or changes to trust boundaries.

## Acceptance in order

1. **Decide one action (P1–P6, R1–R7, E1–E2, AP1, AP3, A1–A3, AE1).** In sdks/wyrd-sdk-{rust,python}/tests/integration/{verifier_building_blocks.rs,test_verifier_building_blocks.py} and sdks/wyrd-sdk-ts/wyrd/tests/integration/verifier-building-blocks.test.ts, exercise actual submitted transaction facts, Service binding, versioned Verifier and original document. Start from the [payment selection](TASK-002-policy-execution.md#acceptance-in-order) and [passage selection](TASK-003-citation-precision.md#focused-selections). Bind both in one graph rather than concatenating results. Pull the registered version, run direct and queued, and inspect the materialized requirements and eventually retained execution. A real provider stub must see the matching marker only after authorized search. Verify no supplied or model-derived cap crosses from the Agent to CEL. Flip only the trusted amount at the boundary. Require both checks to run, joint pass at the limit and aggregate failure above it despite a supported Agent pass. With insufficient document facts, require authored abstention and hold. Verify uncited decisive failure and absent input cannot masquerade as authored abstention. Include separate mandatory claims, fanout identity, pass-rate and drift controls. Match exact Verifier UID/version, subject UID, original evidence, submitted policy source, requirement identity and resolved passage across readback. Do not use post-run queries to fill missing immediate results.
2. **Author and inspect the same contract (P2–P3, R1, R4, R8, AP1, A1–A2).** Compare YAML, Rust constructors, Python Pydantic inputs and authored stubs, TS builders and generated types against the same registered shape. Exercise shipped HTTP, CLI and MCP declaration and result paths with the same fixture, including invalid declarations and default omissions. Inspect OpenAPI and regeneration, no new route or tool, and readback of existing source-only Cards. Update the real-time verification guide in docs/src/content/docs/build-and-verify/verify/verify-a-request-in-real-time.mdx and relevant owner references. Show the trust boundary, supported CEL operations, limits, failure semantics and exact passages. Compare documented examples to exercised inputs and outputs, including the distinction between authenticity and support.

**Preparation status.** [Shared pin](TASK-001-policy-acceptance.md#shared-source-and-commands). The mixed Python journey test_combined_policy_preserves_each_decision at test_verifier_building_blocks.py:2173–2260 exercises the direct and queued matrix. Assertions start at line 2242. **RED** at declaration, unknown policy variant. The existing raw PDF control passed. Run from the repository root:

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- sh -c 'cd sdks/wyrd-sdk-python && .venv/bin/python -m pytest -q --tb=short tests/integration/test_verifier_building_blocks.py::test_combined_policy_preserves_each_decision tests/integration/test_verifier_building_blocks.py::test_a_raw_pdf_is_searched_read_and_cited_without_extraction'
```
 Prepare remaining language and surface cases on the TASK-002 and TASK-004 outputs. Before acceptance review pin the actual combined test names, selectors and readback assertions here. Use the SDK testing builds, isolated repository PostgreSQL and focused named selectors in TESTING.md. The required negative control is a passing Agent paired with a failed CEL check. A passing aggregate alone proves neither branch. No full journey suite during planning.

Repeat TASK-002 SDK checks, `mise run codegen:check`, `mise run docs:check` and affected example checks. At integrated review rerun TASK-002 AP4 on the clean combined candidate with the full verification category, the targeted c1 cases and the three SDK R3000 cases. Keep full language lanes and clean hot-path evidence for that review. No paid provider work.
