# ACCEPTANCE_FIX_REQUIRED for A1 only

Revision 3 · Phase 1 acceptance, attempt 2 · 2026-12-14

[Prior verdict](../phase-1-acceptance-01/verdict.md) · [Independent closure review](findings-validation.md) · [Focused validation](fallback-validation.md)

| Reviewed proof | Requirements | Disposition |
|---|---|---|
| TASK-001 cases 1–5 | 002, 003, 005, 012, 016 | PASS · ACCEPTANCE_READY for E1. FIND-001-1 through -5 closed. |
| TASK-002 cases 1–2 | 016, 018 | PASS · FIND-002-1 closed. Hold the whole task for case 3. |
| TASK-002 case 3 | 016, 018 | FAIL · FIND-002-2 remains open for occurrence scratch. FIND-002-3 and -4 closed for decode, recovery and cancellation. |
| TASK-004 case 1 | 003, 016, 020 | PASS · ACCEPTANCE_READY for the offline map only. FIND-004-1 closed. |

Return A1 alone to the acceptance author. Inspect occurrence memory events
before resetting them for decode. Preserve zero-growth streaming. See the
focused validation for exact placement and the negative control. This is a
remaining evidence gap within the original ten findings. No product decision
changed. A2 and L1 case 2 remain outside this review.

## Identity and verification

The first planning snapshot on fb8bee73d is historical. This review used
the six corrected files on Wyrd HEAD b6ed5d2af6a4bffbeb230ac196076a2b34bc7547
and the [approved spec](../../spec.md). In /tmp/search-proof-LUu4bDb8 the
candidate.sha256 digest is 6b0ab5388ab855286727baf7f93d1d58cd82ec249ae9c6328468fe4f3c03408a
and candidate.tar digest is 67f8f075f5a2cd10643ec0efbdf37c75efcde71f2798d6fc1e27f25d29cecd44.
The tracked binary diff at opening was a36da72434413fad93aa64f41422fb0ba6830b55f0c6794e14e4ed62709115a4
and untracked manifest excluding review outputs was afff5f7d021624ac4f58c6b8d3edc78cc199e8ab5fbb27e2e7370e093e9cdc72.
A concurrent ClickBench result changed outside the reviewed inputs.
All six reviewed hashes and the untracked manifest stayed fixed.

A fresh remediation validator checked the previous reports, corrected tests
and affected owners under the same authority as attempt 1. A separate
reviewer checked the remaining fallback concern. Scope remained in-memory
and offline with no new production or cross-tier boundary.

E1 and A1 RED remain deferred under the [new-entry rule](../../../../spec-driven-development.md#tdd-execution),
TDD NOT_APPLICABLE. Check installed bytes and run selectors and failure
controls when callable. L1 reproduced missing-artifact RED at line 237
and both controls passed. No implementation, integrated behavior or
benchmark result is certified.
