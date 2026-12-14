# TASK-001 · Acceptance review

**ACCEPTANCE_FIX_REQUIRED** · [TASK-001](../../tasks/TASK-001-policy-acceptance.md), scenarios 1–3, P1–P3, P6 checked semantics, R8, AP1 and AP3. No runtime work released.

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

[behavior-rev](task-review-behavior.md) covered declaration through HTTP refusal, tests, rules and consumer boundaries. [domain-rev](task-review-domain.md) checked CEL schema soundness, work bounds and conformance. A fresh [ponytail-rev](findings-validation.md) validated both reports against source and reran the focused checks. Persistence, execution lifecycle and cross-SDK delivery belong to later tasks. This test delta introduces no production abstraction, shared state or recovery change requiring another specialist.

## Reconciled proof matrix

| Scenario and requirement | Owner and evidence | Acceptance |
|---|---|---|
| 1 · P1/P2/R8/AP1 narrow wire examples | Check at mod.rs:824–856 has no policy. Positive decode failed as expected at :1210 on unknown variant. Validation, check equality and the three refusal examples at :1211–1225 are present but unreached. Deferred-slot positive and negative control at :1264 passed. | PASS for the literal example and refusal subset only. |
| 1 · P2/R8/AP1 preservation and classification | mod.rs:1205–1225 cannot expose trimming or wrong error family. Generated Check closure and dependency isolation remain candidate artifact inspections. | FAIL, FIND-001-2 |
| 2 · P2/P3/AP1 refusal | Authenticated POST via pg_card_declaration_route.rs:1826,8659–8694 → components/cards/routes.rs:552–583 → service.rs:817–856,2343–2370. First optional read returned 400 WYRD_REGISTRY_400_INVALID_CARD_SPEC instead of WYRD_SPEC_400_VALIDATION at :8694. Five tenant counts at :2591 passed. No later observation. Inspect placement before transaction at candidate review because rollback also leaves zero rows. | FAIL, FIND-001-1 |
| 3 · P2/P3/AP1 admission variants | The only request shape is at :8669–8680. No malformed versus authored matrix. | FAIL, FIND-001-2 |
| 3 · P1/P3/P6/AP1/AP3 checked operations | Current Vala source lacks the proposed tests. Historical cases cannot certify this port. | FAIL, FIND-001-3 |

## Test-first evidence and disposition

Both focused commands in TASK-001 ran against the pinned source. The wire control passed. The new wire and HTTP failures establish RED for missing policy decoding only. The HTTP route reached the no-write checks before failing on the error family. Later expressions did not run. No prior verdict or late implementation was identified. No deferral was granted for unwritten compiler tests. Candidate-only artifact inspection remains separate. FIND-001-1 through FIND-001-3 govern resubmission.

Return the [validated findings and corrections](findings-validation.md) to the acceptance author for a separately pinned test-only revision and fresh acceptance review. No implementation verdict, remediation task or specification revision.
