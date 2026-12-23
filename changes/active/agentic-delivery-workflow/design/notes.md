# Establish the agentic delivery workflow

Status: finalized

## Outcome

PR 1 gives contributors and agents one starting point for small, independently
reviewed changes on `main`. The working tree already contains the process edits.
Validate them together and correct inconsistencies where they are defined.
The [initiative roadmap](../../../initiatives/test-gate-runtime/roadmap.md)
places locked installation in PR 2 as the first slice of CI recovery.

## How delivery works

The [development workflow](../../../spec-driven-development.md#delivery-sequence)
owns the sequence. Repository guidance and the [skills](../../../../.agents/skills)
explain the same decisions to humans and agents. After human spec approval,
plan independently mergeable slices. For each authorized slice, the delivery
coordinator assigns one writer, checks independent local review and verifies
the merged result before releasing dependent work. Review fixes against
the finding and affected behavior. Escalate unresolved problems to the
maintainer. Keep the packet active through merge and confirm the integrated
outcome before retirement.

Apply [verification scope](../../../../TESTING.md#which-lane-do-i-run) and
[assertion review](../../../../AGENTS.md#testing) to reduce repeated work
while keeping required journeys and negative cases. Preserve the existing
[bounded direct instruction](../../../implementation-execution.md#change-contract)
path.

## Landing boundary

The maintainer selected a single baseline PR for the skills, guidance,
initiative consolidation and CI recovery notes including startup. The delivery instructions
must resolve to the skills and records they reference on the first checkout.
The [one-time exception](../../../initiatives/test-gate-runtime/design.md#temporary-ci-recovery-policy)
covers demonstrated pre-existing CI failures on this PR. Independent review
and existing branch protections still apply. Confirm the baseline on `main`
before starting CI implementation. No product deployment is involved.
