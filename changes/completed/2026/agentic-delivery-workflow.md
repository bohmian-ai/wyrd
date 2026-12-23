# Agentic delivery workflow

**PASS** on 2026-12-23 for `SPEC-agentic-delivery-workflow` revision 2.
[PR #251](https://github.com/bohmian-ai/wyrd/pull/251) merged TASK-001 into
`main` at `7eddd24981bf9efe32f867bdbfa967c48dea0e57`. The merged tree
matches independently reviewed head `a9833e251`.

## Delivery and verification

The [delivery workflow](../../spec-driven-development.md#delivery-sequence)
and [wyrd-deliver](../../../.agents/skills/wyrd-deliver/SKILL.md) keep one
approved packet through independently mergeable slices. Each slice has
one writer and independent review before publication or repair pushes.
Dependent work waits for the verified merge. Focus fixes on affected
behavior and escalate unresolved problems to the maintainer. Keep the
packet active until integrated acceptance.

To avoid repeated work, reuse [valid verification](../../../TESTING.md#which-lane-do-i-run)
and [inspect new or changed assertions](../../../AGENTS.md#testing),
acceptance proof and affected regressions. Required checks, real journeys
and negative cases remain mandatory. Review traced focused and broad
verification and confirmed all eight workflow skills and prompts through
both discovery paths.

The [CI roadmap](../../initiatives/test-gate-runtime/roadmap.md) preserves
all 18 [revision 2 obligations](../../initiatives/test-gate-runtime/requirements.md)
and 26 research files. The [20 superseded tasks](../../inactive/test-gate-runtime/README.md)
grant no implementation authority. CI execution and product code were unchanged.

## Merge evidence

[PR CI](https://github.com/bohmian-ai/wyrd/actions/runs/51438442329) failed
during locked installation. Missing CMake checksums and pnpm dependency
files also affected the [base run](https://github.com/bohmian-ai/wyrd/actions/runs/51424326296).
Downstream builds and tests remained unverified. Under REQ-004, the
baseline exception expired when #251 merged. Locked installation failures
still block the startup repair.

The repository maintainer personally merged #251, providing
[human approval](../../spec-driven-development.md#merge-approval).
GitHub recorded no separate approving review.

## Subsequent policy change

After #251 landed, the maintainer directed that the [Stage 1 recovery policy](../../initiatives/test-gate-runtime/design.md#temporary-ci-recovery-policy)
apply to every PR, including [this completion PR](https://github.com/bohmian-ai/wyrd/pull/252).
This replaces REQ-004’s restriction on later process edits. Each PR must
establish its own acceptance evidence and account for all failures.
