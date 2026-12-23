# TASK-003 · Acceptance review

**ACCEPTANCE_FIX_REQUIRED** · [TASK-003](../../tasks/TASK-003-citation-precision.md), scenarios 1–4, R1–R8 and A1–A4. No runtime work released.

## Reviewed source

One Wyrd repository, WORKING_TREE. [Approved specification revision 2](../../spec.md), [Verifier authority](../../../../../architecture/wyrd-design.md#verifier), [testing rules](../../../../../TESTING.md) and [change workflow](../../../../spec-driven-development.md) govern this first acceptance review. The starting source includes existing dependency, hosted workspace, sandbox and architecture edits. The acceptance delta is confined to the four test paths listed in [the source pin](../../tasks/TASK-001-policy-acceptance.md#shared-source-and-commands). No production edits were made for this review.

| Identity | Value |
|---|---|
| HEAD | `f7aedde3cfc531952a18438f234c5457324bf602` |
| Dirty base SHA-256, binary HEAD diff excluding the four paths | `ea51e2a6d05e5de93364cc23cdfe08649bb097e71fe73227ba51ee6d23e24ea9` |
| Test-only SHA-256, binary HEAD diff on those paths | `e9d9f366f516b20264bfa719dfc8640a68c273f152759644b61450a5a58615fa` |
| Complete tracked diff SHA-256 | `58face3aa1707917e78fa3f576ab17055673c1c30e8a548343b0fad01d37ae39` |
| Untracked inputs SHA-256, 30 files | `bcd2ea9a215932a5ee04757d9da09a36170f7ce60859419024eee67089129acb` |

For untracked files use `git ls-files -o --exclude-standard -z`, excluding this packet's review directory. Sort raw paths and hash the concatenation of each path, a NUL and the raw SHA-256 digest of that file. Both base and candidate include the same untracked design, specification and tasks. No other repository is a candidate.

## Independent assignments

[behavior-rev](task-review-behavior.md) covered the wire and SDK journeys and repository rules. [invariant-rev](task-review-invariant.md) covered attempt isolation, selection, custody, charging and comparative waits. [system-rev](task-review-system.md) covered correction, errors, settlement and aggregation. A fresh [ponytail-rev](findings-validation.md) reconciled the reports and source. A [separate focused reviewer](task-review-fixture.md) corroborated the new fixture concern. These assignments cover the affected boundaries. No new production synchronization, persistence, authorization mechanism or abstraction in this test delta required additional review.

## Reconciled proof matrix

| TASK-003 · approved r2 | Actual proof and control | Status |
|---|---|---|
| 1 · R1–3, R8, A1 | mod.rs:1234–55 checks two serialized keys and any validation error for three combinations. The passing deferred-slot control cannot distinguish precision or claims. | FAIL FIND-003-1 |
| 2 · R2, R5–7, A3–4 | test_verifier_building_blocks.py:2129–61, conftest.py:536–574 use a real issued ID and null quote, two requests, marker, page and retained equality. Lines 2263–2309 control explicit read only. | FAIL FIND-003-2, FIND-003-5 |
| 3 · R4, R6, R8, A2 | Python :2163–70 checks immediate outcome and both details via support.py:180–185. Combined :2218–60 depends on CEL. engine/tests.rs:2009 protects existing optional handling only. | FAIL FIND-003-2, FIND-003-3, FIND-003-5 |
| 4 · R7, A4 | workspace/tests.rs:2078–2130 measures workspace ownership and metadata refusal. Neither passage lifetime nor a matched work comparison is measured. | FAIL FIND-003-4 |

## Test-first evidence and disposition

The primary ran TASK-003's two focused selections using the shared target/spec-acceptance Rust cache and isolated repository PostgreSQL for Python. Deferred-slot and explicit raw PDF controls passed. The new Rust test and Python journey both stopped on unknown allow_uncited_inconclusive. The SDK loader failed before hosted selection or settlement. This establishes declaration RED only. No previous acceptance or late implementation identified. No blanket deferral applies to the existing tool and engine harnesses. FIND-003-1 through FIND-003-5 govern resubmission.

Return the [validated findings and corrections](findings-validation.md) to the acceptance author for a separately pinned test-only revision and fresh acceptance review. No implementation verdict, remediation task or specification revision.
