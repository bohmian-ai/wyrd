---
id: TASK-004
kind: implementation
status: proposed
spec: SPEC-policy-citations-benchmark
spec_revision: 2
requirements: [E1, E2, R5, R6, R7, AE1, A4]
depends_on: [TASK-003]
---

# Reuse verified sources without changing evidence

Use TASK-003’s bounded issued passages and final validation as the output boundary. Preserve [source custody and borrowed traversal](../design/retrieval.md#ownership-and-limits) across tool reads and settlement. Do not change the ranking, indexing or authorization model.

## Ownership

Under crates/wyrd/wyrd-server/src/verification/hosted, carry an optional already populated source handle from evidence.rs staging to the exact immutable mount. Workspace::units_for currently reads the staged document even on an extraction hit. Use the retained verified owner when available, otherwise the existing staged bytes and digest. Share canonical PDF and source-line traversal in crates/wyrd/wyrd-extract/src/{units,extract}.rs with TenantEvidence::located. Keep index.rs coalescing and accounting. The blocking reader holds the owners, never a reference or an async lock. Do not alter fallback, scratch, Office or projection authority. No migration or search service.

## Acceptance in order

1. **Find and cite original text (E1–E2, R5–R7, AE1).** In crates/wyrd/wyrd-server/tests/integration/pg_citation_index.rs:577 and 1163 use the selector below. Assert actual citations, one extraction across repeated File and Artifact requests and storage reuse after restart. Observe per-document work at one and fifty citations. Pin the TASK-003 output for matching resident/fallback calls. Exercise PDF and CSV, CRLF, empty lines, late and absent matches, cross-line and overlapping occurrences, duplicate mounts and selected-content refusal. Compare delivered units, order, locators, correction, verdict and refusal, excluding temporary IDs.
2. **Serve repeated calls under pressure (E1–E2, R7, AE1, A4).** Same file at 2130 checks cancellation and memory return. Extend its measured search path and hosted workspace tests when TASK-003 provides charged selection. Trace source reads, hash operations, owned projection bytes, scans and delivered bytes from dispatch through release. For warm repeated calls require positive returned evidence with zero reread, redigest or untouched-unit copies. Force retention failure and verify the probes register staged work. Keep oversized, concurrent, cross-tenant and cancelled attempts isolated. Assert no budget increase or owner retained after final release. Compare R7 operations with explicit quotes. A cache hit alone cannot establish these bounds.

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-server --features test-support --test integration -E 'test(=pg_citation_index::index_work_is_per_document_at_one_and_fifty_citations) or test(=pg_citation_index::a_raw_policy_pdf_is_cited_from_one_extraction_across_runs_and_a_restart) or test(=pg_citation_index::a_cancelled_build_publishes_nothing_partial_and_returns_its_memory)'
```

All three PostgreSQL controls passed with the current server build and isolated repository database. These are existing controls. New resident/fallback and last-reader measurements need the actual selection lifetime and remain deferred for acceptance preparation. Pin those assertions separately before implementation. Use [shared pin and Rust checks](TASK-001-policy-acceptance.md#shared-source-and-commands), the repository server build and targeted hosted/extract checks. The competitive time comparison belongs to TASK-006.
