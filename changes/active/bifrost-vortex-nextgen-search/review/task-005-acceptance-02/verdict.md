# TASK-005 acceptance review 02

**ACCEPTANCE_READY** for both cases of [TASK-005](../../tasks/TASK-005-history-bytes.md#acceptance-in-order) under [approved revision 4](../../spec.md).
Only the supplied-input history byte component is released for implementation.
The [first verdict](../task-005-acceptance-01/verdict.md) is superseded for these revised cases.

## Subject and independence

Acceptance mode, remediation review. The only repository is
`/home/thorrester/orca/workspaces/wyrd/searc`, WORKING_TREE at
`d1799b41a48a895090f9a4d02b1d1b2d3a762a75`. SHA-256 identities follow.

```text
552b819cd75e242196173e981d9a4544ca41cef2fd3a24dcd149cbc838e37508  git diff --binary HEAD
d947037875c6f2a8624e8e22afa5599a83ccace3d7ef46b6814344a415afebc5  untracked manifest
0328590351701206c6ff231246d108042daf98a41bbc3cf9d776de2b728b1254  tasks/TASK-005-history-bytes.md
7e07e27fdb198d02bc2ae7554429087ac4e2f78ebecb18b2d047a198b0b939f9  spec.md
4402149d7828fcbad1a300a635fea6f455287ffe83f7230b43d9040ae8aa6dd6  plan.md
```

The manifest hashes the sha256sum output for nonignored untracked paths
in C-locale byte order from the repository root, excluding only this
round's directory. The pins remained stable through review.

Fresh ponytail-rev [independently checked closure](findings-validation.md)
against the prior packet, current callers, [Variant shredding](../../../../../architecture/bifrost-design.md#variant-shredding)
and [component lane](../../plan.md#component-lane). The first round's
behavior and persistent-data reviews remain applicable. Only scenarios
and planning records changed. No new ownership, state, lifecycle, recovery
or cross-tier boundary required further specialist review. No new finding arose.

## Acceptance matrix

Locations refer to the Redux owner under `src/vortex/variant/history/`.
Results assess scenario readiness. All three prior evidence gaps are closed.

| Case | Authority | Decision and proof boundary | Result |
|---|---|---|---|
| 1 · lines 49–80 | REQ-016, 018, 022 | Trace projection and bulk attributes through encode.rs, region.rs and decode.rs. Inspect sealed ranges after dropping A1 state. Four physical parts under collision and independently labeled occurrences across binding changes cover FIND-005-1 and FIND-005-2. | PASS |
| 2 · lines 82–103 | REQ-012, 016, 018, 022 | Follow encode.rs rollover and occurrences.rs fallback under both bindings. At work.rs and decode.rs separate required read refusal from writer exhaustion and corruption. Hold retained output through a successful retry and verify release on drop. Covers FIND-005-2 and FIND-005-3. | PASS |

**Behavioral verification.** No executable byte candidate or test delta exists.
A1 evidence covers the in-memory predecessor only. Implementation must supply
the inline tests, observed controls, exact selectors and execution results
for candidate review. No tests or benchmarks ran.

**TDD and history.** Both journeys are new. TDD is `NOT_APPLICABLE`.
Acceptance precedes implementation. No late review applies. The historical
TASK-002 report limitation remains recorded in the validation report.
No release of postings, production integration or timing is implied.
