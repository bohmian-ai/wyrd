# TASK-006 acceptance review 02

**ACCEPTANCE_READY** for cases 1–4 only. This releases implementation of
the supplied-input text and exact identifier indexes. FIND-006-1 through
FIND-006-3 are closed at scenario level. No new findings.

Cases 5–6 and FIND-006-4 through FIND-006-6 remain outside this decision.
Review them separately with the actual posting reader from cases 1–2,
003 candidates and reopened 005 histories.

## Review subject

Acceptance mode, remediation of [round 01](../task-006-acceptance-01/verdict.md).
The subject is [TASK-006 cases 1–4](../../tasks/TASK-006-file-indexes.md#acceptance-in-order)
under [approved revision 4](../../spec.md), the [component lane](../../plan.md#component-lane),
[Bifrost write editions](../../../../../architecture/bifrost-design.md#vortex-write-editions)
and [executable acceptance](../../../../spec-driven-development.md#executable-acceptance).

Only repository reviewed was `/home/thorrester/orca/workspaces/wyrd/searc`.
WORKING_TREE at `a90a6e71888a05543da10dd83d91fe22a952835d`. SHA-256 pins follow.

```text
c276404e07c6423b99259da6f8eb9422b4cedbaf26072a1b76d1ec1ee4c79941  git diff --binary HEAD
e37a017cafa9a899d8fa1ca29395369c26313178e72d68d53c06a6efb16fd162  untracked manifest
7e07e27fdb198d02bc2ae7554429087ac4e2f78ebecb18b2d047a198b0b939f9  spec.md
3e1db2c93b756d6a36b90e42cadc4e262a279ae6d2108149b8700f028d1adc2a  plan.md
696ae0c62dd6db01aa3aca8f120ff6f8781ff0fb90b4dd6b2ac2a55f3902ff76  tasks/TASK-006-file-indexes.md
```

The untracked manifest hashes the output of `sha256sum` on repository-relative
nonignored untracked paths sorted in C-locale byte order. Only this review
directory was excluded. Pins remained stable through close.

A fresh [ponytail-rev validator](findings-validation.md) checked the revised
scenarios against the source and [prior findings](../task-006-acceptance-01/findings-validation.md).
Prior behavior and domain discovery cover the same component, encoded
data and visibility boundaries. The plan and task changed. No new service,
shared lifecycle, architectural, cross-tier or recovery boundary required
additional discovery or specialists.

## Acceptance matrix

Paths start at `crates/vala/vala-bifrost-redux/src/`. PASS measures the
adequacy of the scenarios and planned controls.

| Case and REQ | Owner and distinguishing proof | Result |
|---|---|---|
| 1 · 002, 003, 009, 013, 016 | vortex/text/mod.rs and acceptance.rs. Detached phrase evaluation must read positions without body decodes. Forced exact evaluation decodes bodies and agrees. Incompatible coverage recovers a known missing match. | PASS · FIND-006-1 closed |
| 2 · 005, 009, 012, 016 | vortex/text/index.rs and work.rs. Check supplied scores and refusal controls. Independently damage a consumed position inside a readable range and a required range. Both must fail and release grants. | PASS · FIND-006-2 closed |
| 3 · 016, 019, 022 | tables/traces/projection.rs and spans.rs. The unchanged two-hour, full-key comparison retains real range and decode controls, absent coverage fallback and required damage checks. | PASS · prior proof retained |
| 4 · 012, 016, 019, 022 | tables/traces/input.rs and projection.rs. The visible walk must include U’s other-hour sibling and exclude W’s visible sibling when its only link is hidden. Preserve direct-only membership, conversation equality and cleanup. | PASS · FIND-006-3 closed |

## Verification limits

**Behavioral evidence.** Source and scenario review only. Task 001 supplies
existing in-memory controls. Actual component tests, selectors, observations
and execution evidence are due at implementation and candidate review.

**TDD.** All four detached operations are new. TDD is `NOT_APPLICABLE`.
There was no baseline test delta or implementation candidate. No runtime
tests or benchmarks ran.

**Review history.** This supersedes round 01 only for cases 1–4 before
implementation. No late acceptance applies. Production registration,
Oracle integration, rollout and benchmark authorization remain separate.
