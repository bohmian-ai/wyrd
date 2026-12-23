# TASK-003 · Acceptance remediation review 04

**ACCEPTANCE_READY** for [TASK-003](../../tasks/TASK-003-citation-precision.md), scenarios 1–4 under [approved revision 2](../../spec.md). [Independent validation](findings-validation.md) closes FIND-003-4. No open findings. This releases only TASK-003 for production edits.

## Subject and integrity

One Wyrd WORKING_TREE. The [previous verdict](../acceptance-003-r2-03/verdict.md) records the dirty starting source and prior reviews. The governing references are [Verifier architecture](../../../../../architecture/wyrd-design.md#verifier), [workflow](../../../../spec-driven-development.md#review-and-remediation) and [testing rules](../../../../../TESTING.md). All digests below use SHA-256.

| Input | Identity |
|---|---|
| HEAD | `f7aedde3cfc531952a18438f234c5457324bf602` |
| Tracked before acceptance authoring | `ea51e2a6d05e5de93364cc23cdfe08649bb097e71fe73227ba51ee6d23e24ea9` |
| Review 03 tracked | `da2706a93d9322cbfc5fba90ed2d825234142543f9e41f97750765c46485ea66` |
| After schema assertion correction, before hosted revision | `d569e10c9e87346559b54a662cb3fcf1feadf13648518f4b58fc1a258f2a4dec` |
| Corresponding 40 untracked inputs | `be29f077c642819d3ea698dc7b6d5409ad4e7c945e3e16aef73bc5d0f38d5d9d` |
| Reviewed git diff --binary HEAD | `7b8c815c1af8d7ebc59817e0bbaa0040f70280450be547f37a1395c0a954f26a` |
| Reviewed 40 untracked inputs | `7bb3072f064589a083735f6bb83c5020180734b9467c63ae9e4dffccd225b052` |
| [Test snapshot including both test hooks](../../tasks/TASK-003-citation-precision.md#find-003-4-evidence) | `1334c9fb19052781b3aa92645524afc343290f6f75bc782fc0920a8eb0bca8a7` |

The pre-remediation dirty file snapshot plus HEAD for clean paths reproduced the intermediate tracked digest with nine-character Git abbreviations. Restoring the previous schema assertion in that comparison reproduced review 03. Untracked hashes concatenate sorted paths, NUL and raw file digests, excluding the packet review directory. The pins matched at close. The latest code delta contains tests and test-only hooks. Earlier unrelated dirty production changes remain outside scope.

## Independent review

The fresh [invariant reviewer](task-review-invariant.md) traced reservation, rollback, cancellation, registry ownership and measurement placement. A fresh [ponytail reviewer](findings-validation.md) checked closure, schema semantics, test identity, coverage, controls and specialist applicability. Unchanged behavior and settlement evidence carries forward from review 03. No new cross-tier implementation, security boundary, persistence, recovery mechanism or production abstraction warranted additional discovery, repository, domain, system or maintainer review. Neither reviewer authored the tests.

## Acceptance matrix

| Task and spec | Producer, consumer and distinguishing proof | Result |
|---|---|---|
| 1 · R1–3, R8, A1 | Verifier declarations and transforms, engine sibling isolation and saved Python outcomes retain review 03 evidence. blocks_agent.rs 1950 onward checks invocation-local guidance. The revised assertion finds the reference alternative by property and requires exact type and required members regardless of order. | PASS |
| 2–3 · R5–6, R8, A2–3 | Carry forward the checked-in workspace Cards, generated originals and actual issued IDs in Python conftest.py 515–579 and test_verifier_building_blocks.py 1529–1545. | PASS |
| 2 · R2, R5–7, A3 | pg_citation_index.rs 2785–3037 distinguishes a valid original suffix from the displayed window through correction and final settlement. Source acceptance reran. Review 03 covers exhaustion, nested tools, projection, retries and PR validation. | PASS |
| 3 · R4, R6, R8, A2 | Python 2130–2240 and 2288–2316, engine tests 2141–2245 and server engines.rs 177–201 retain direct, queued, failure, recovered detail and drift isolation evidence. | PASS |
| 4 · R7, A4 work and expansion | pg_citation_index.rs 2499–2778 and 3040–end retain matched extraction, fitting and oversized selection, delivered-ID and settlement comparisons. Calibration, explicit validation, restart and compact source controls reran. | PASS |
| 4 · R7, A4 issuance and lifetime | Hosted tools/pg_tests.rs 1325–1479 sends the actual declaration through the engine to HostedTools::open. Workspace pg_tests.rs 305 onward observes UTF-8 charge deltas, refusal after projection, cancellation, retry isolation and final release. Tools pg_tests.rs 1096–1323 checks partial replies and refusal before copying with only scratch removed. The deployed no-mount Artifact route retains scratch. The two paths have separate controls. | PASS |

## Execution and limits

The exact focused commands in TASK-003 ran against this pin. All selected cases executed. Every failure was an unknown `citation_precision` field at declaration.

| Selection | Ran | Controls passed | Expected RED |
|---|---:|---:|---:|
| 3 · Agent integration | 8 | 2 | 6 |
| 5 · Workspace | 6 | 3 | 3 |
| 6 · Artifact | 3 | 1 | 2 |
| 7 · Hosted integration | 10 | 6 | 4 |

**Test-first history.** The missing declaration is observable before implementation. Both new source controls reach real issuance. No compilation or setup failure counts as RED. Earlier acceptance reviews preceded implementation. FIND-003-1, -2, -3 and -5 remain closed. This third remediation resolved the incomplete policy setup with no additional obligation.

**Behavioral limits.** Passage-specific assertions beyond decoding remain unexecuted. Candidate review must demonstrate passing passage behavior, calibrated allocation signals on the actual consumer thread, the policy handoff, rejection before retention, refunds, last-reader release and real delivery through settlement. Recheck unchanged journeys and SDK projections at their assigned gates. No production waits were added. This acceptance review makes no implementation or performance claim and launches no further work.
