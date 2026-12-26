# TASK-005 acceptance review 01

**ACCEPTANCE_FIX_REQUIRED** for both cases of [TASK-005](../../tasks/TASK-005-history-bytes.md#acceptance-in-order).
No production edits are released. The approved contract settles the decisions.
Return the scenario corrections in [findings validation](findings-validation.md)
to `$wyrd-plan`, refresh the task pin and resubmit both cases for independent acceptance.

## Subject

First acceptance review of the independent history byte component under
[approved revision 4](../../spec.md), [component lane](../../plan.md#component-lane),
[Variant shredding](../../../../../architecture/bifrost-design.md#variant-shredding)
and [executable acceptance](../../../../spec-driven-development.md#executable-acceptance).
Only repository reviewed was `/home/thorrester/orca/workspaces/wyrd/searc`.
WORKING_TREE at `d1799b41a48a895090f9a4d02b1d1b2d3a762a75`. SHA-256 pins follow.

```text
25eb9eab92c862113b0b5738face31eab26e422c35634c387ec4942f306c82f7  git diff --binary HEAD
d80c06cde0ec0ed02ac3294967af509e25e730eba0683c42f29d3589f0dd1df1  untracked manifest
7e07e27fdb198d02bc2ae7554429087ac4e2f78ebecb18b2d047a198b0b939f9  spec.md
d7fc6cfd1522c7f364ffad756b4c5947743da7cc43628e84fca59e9b9c28b36c  plan.md
b50c168288d9a2810ef6e59b3096aabc9154d2564752bbaca8305aa89ace62cd  tasks/TASK-005-history-bytes.md
```

The manifest hashes the output of `sha256sum` for each nonignored untracked
path from the repository root in C-locale byte order. Only this review
directory was excluded. Reviewed inputs were unchanged at close.

## Coverage and decision

Paths below are relative to `crates/vala/vala-bifrost-redux/src/`.
The reviews traced `tables/traces/projection.rs:97` and the bulk schema
at `tables/traces/spans.rs:84` into `vortex/variant/history/`.
The matrix assesses proposed observations at that owner.

| Case and authority | Decision and available controls | Proof assessment |
|---|---|---|
| 1 · REQ-016, 018, 022 | Reopen sealed ranges after dropping live Arrow handles. Compare independent originals and inspect prefix edges. See `encode.rs:349–415`, `decode.rs:134–153`, `plan.rs:184–212` and `acceptance.rs:100–165`. | FAIL · Recovery and prefix topology are testable. Sealed payload uniqueness and logical field selection remain unproved. FIND-005-1 and FIND-005-2. |
| 2 · REQ-012, 016, 018 and retained binding under 022 | Exercise rollover, refusal, canonical fallback, interruption and damaged references. See `encode.rs:363–401`, `work.rs:37–122`, `occurrences.rs:143,391,428` and `decode.rs:92–112`. | FAIL · Writer pressure and corruption controls are credible. Alternate field selection on fallback and required read admission with live output remain unproved. FIND-005-2 and FIND-005-3. |

## Independence and limits

[Behavior discovery](task-review-behavior.md) covered both journeys,
caller guarantees, owner reuse, rules and failure paths. [Domain discovery](task-review-domain.md)
covered persistent bytes, bindings, grants and recovery. A fresh
[validator](findings-validation.md) checked both against source and reconciled the findings.
The component has caller-owned state and local failure handling. It changes
no shared lifecycle, service recovery, tier boundary or ownership architecture
requiring a separate invariant, system, repository or maintainer reviewer.

**Behavioral verification.** Source and scenario review only. Existing A1
assertions cover in-memory behavior. They cannot prove independent byte
recovery. No runtime, timing, integration or candidate result is claimed.

**TDD.** `NOT_APPLICABLE` for both new byte journeys. No new test source,
baseline RED or selector was required. No tests or benchmarks ran.

**Prior acceptance.** TASK-002 evidence remains scoped to A1. This first
TASK-005 review precedes implementation. No prior remediation or late
acceptance applies. The findings concern evidence gaps only.
