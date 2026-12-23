---
id: TASK-005-R1
kind: remediation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 10
requirements: [REQ-007, REQ-013, REQ-014, REQ-015, REQ-016]
original_task: TASK-005
findings: [FIND-TASK-005-1, FIND-TASK-005-2, FIND-TASK-005-3, FIND-TASK-005-4, FIND-TASK-005-5, FIND-TASK-005-6, FIND-TASK-005-7, FIND-TASK-005-8]
---

# Complete the declared Artifact inspection journey

A reviewer must be able to discover an output, request the advertised bounded
selection, receive correct content within managed limits, and support its
judgment with accepted exact-source evidence. Close the eight validated gaps
without replacing the working download custody path.

## Subject and authority

Original task: [TASK-005](../../tasks/TASK-005-artifact-inspection.md).
Reviewed base: `512b8cbbab58d2043be9fb2c37a1506756d6d189`.
Reviewed candidate: `b4e1ed3632c8190681773f67fa1d6f3e615e316b`.
Read [verdict](verdict.md) and
[validated findings](findings-validation.md#retained-findings) for the diagnosed
paths, exact locations, requirement references and evidence. Those findings
define closure; the labels below summarize their correction boundaries.

The revision-10 frontmatter preserves the original task's assignment. The
reviewed candidate contains approved spec revision 9; its working-tree successor
must not silently change this remediation's scope. The current maintainer
decisions override older wording: Agent-only tools, accepted authority through
the deadline, revocation effective next run. No new approval is asserted by
this task.

## Correction boundary and observable closure

1. **Advertise supported selections** — FIND-TASK-005-1; REQ-015; original
   scenarios 1/4. Correct the existing hosted descriptor to match the typed
   request contract, including page, sheet, text and auto's actual wire shape.
   A provider-request schema assertion must accept those requests, followed by
   the existing real-server content assertions. Parser acceptance alone is
   insufficient.

2. **Keep inspection inside managed memory** — FIND-TASK-005-2; REQ-016;
   original scenarios 1/4/6. Keep source charges alive with their buffers and
   account workspace/materialized selection/media allocations through existing
   resource owners. Focused owner tests observe retained charges, capacity
   refusal and release on success, failure and cancellation. A hosted negative
   flow proves insufficient capacity delivers no image. Preserve existing Busy
   handling; do not introduce another memory ledger or require RSS benchmarks.

3. **Return faithful GIF frames** — FIND-TASK-005-3; REQ-015; scenario 4.
   Correct composition at the shared reader, or explicitly refuse unsupported
   disposal semantics. Use partial-frame Background/Previous fixtures and a
   hosted later-frame readback. Success must carry correct pixels; silently
   stale pixels cannot pass.

4. **Validate continuation bounds** — FIND-TASK-005-4; REQ-016; scenario 4.
   Apply existing row/position invariants to decoded cursors. A 201-row tiny
   table with an edited cursor must be refused or return at most 200 rows;
   ordinary continuation still preserves exact source and projection. Reuse
   pagination/refusal owners; cryptographic cursor infrastructure is not
   required merely to enforce the ceiling.

5. **Open selected PDF/TIFF visual pages** — FIND-TASK-005-5; REQ-015–016;
   scenario 4. Extend the shared reader/format owner with the specifically
   required bounded page conversion, using existing extraction and managed
   resource mechanisms. A real hosted journey delivers actual selected-page
   pixels with exact source/digest/selection for both formats. Reader tests
   cover page bounds, invalid selections and resource refusal. Text extraction
   or asserting PDF image refusal does not establish visual inspection.

6. **Select admitted external files** — FIND-TASK-005-6; REQ-013, REQ-015–016;
   scenario 6. Extend existing registered-MCP/source custody to admit an opaque
   tenant/invocation/integration-bound accessible file source and route it
   through the shared selection reader. The registered fixture must supply the
   source, then open must deliver a selected crop/table/text portion with exact
   external provenance/digest to the provider. Foreign tenant/invocation
   handles deliver no bytes. Preserve exact external permissions, credentials,
   screened destinations and upstream schemas/pagination.

7. **Accept citations to dynamically consumed evidence** — FIND-TASK-005-7;
   REQ-015–016; scenarios 2/5/6. Extend existing evidence admission,
   EvidenceReferences and citation validation for consumed exact sources.
   A real citation-requiring check discovers a prior output, opens it and
   returns an issued location citation that the verification consumer accepts.
   Unconsumed, foreign and invented references remain refused. Echoing
   Card/path/digest from a probe action does not close this seam.

8. **Prove retention or report its absence** — FIND-TASK-005-8; REQ-016;
   scenario 5. Supply a focused hosted custody/capture journey proving that
   existing policy leaves the exact consumed original/reference usable after
   temporary content is unavailable, and that inability to retain is explicit
   in the model-visible result. Existing exact durable references may suffice.
   Change production only if this evidence exposes missing behavior. Actual
   compaction-trigger testing remains TASK-007.

Existing consumers include hosted model requests, registered external tools,
verification citation validation and later exact-source rereads. Reuse those
owners rather than adding a parallel inventory, extraction, capture or citation
pipeline. Keep no-overwrite transfer, verified staging/cleanup, digest-bound
original mapping, tenant isolation, delayed-CI publication and direct external
media delivery intact. Correct selection/limitation documentation and regenerate
affected projections through their owners.

Non-goals: standalone artifact HTTP/MCP/SDK/CLI surfaces, mid-run grant refresh,
arbitrary URL fetch, OCR, browser/notebook/pickle execution, automatic external
Run/Card import, MLflow-specific adapters, new retention policy and unrelated
TASK-004 changes. Dropping a required format or source needs explicit approved
scope revision rather than a refusal-only remediation.

## Focused verification and handoff

Use existing Python hosted journeys/registered fixtures in
`test_verifier_building_blocks.py`, with distinct real check/capture scenarios
where necessary. Run each affected/new test by its confirmed node ID or exact
selector through the existing Postgres wrapper:

```bash
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/test_verifier_building_blocks.py -k <confirmed-focused-selector>'
```

Use in-module shared-reader and hosted resource/cursor tests for their owners:

```bash
mise exec -- cargo nextest run --locked -p wyrd-loader --lib -E 'test(=<confirmed-reader-test>)'
mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(=<confirmed-hosted-test>)'
```

These are runner shapes, not claimed executed commands or predetermined new test
names. Confirm actual names after implementation and record exact commands,
assertion locations, results and remaining limitations against the resulting
candidate. Reuse appropriate existing focused download/custody tests when their
owners change. Do not substitute unit tests for model/citation/capture journeys.

Run affected fmt/lints, Python formatting/lints/typecheck, codegen:check for typed
contract changes, docs:check for documentation, check:deps if dependencies
change, and check:tenant-isolation for external/evidence admission changes.
Do not require full journey suites, broad gate, benchmarks or historical RED
recreation for this remediation. Return implementation evidence to the caller;
do not launch another review or perform Git actions.
