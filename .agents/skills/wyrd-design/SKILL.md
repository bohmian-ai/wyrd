---
name: wyrd-design
description: Scope a Wyrd initiative, feature or change with the user. Agree on shared architecture and select the smallest safe deliverable before specification.
---

# Wyrd Design

Start with the user's outcome. The user owns design decisions and finalization.

## Start or resume

Before creating files, apply the [scope classification](../../../changes/spec-driven-development.md#change-artifact-lifecycle).
State the proposed scope and why. Ask what can ship independently, what must
move together and whether one failure should hold up the rest. Use available
evidence to answer before asking the user. Preserve the entire goal even when
only one increment is selected.

- For an initiative or a feature spanning several changes, maintain shared
  decisions in `changes/initiatives/<slug>/design.md` and a short `roadmap.md`
  with outcomes, dependencies, status and the next recommended change. Settle
  the shared architecture, risks, migration and release conditions. Defer the
  private design, detailed tests and tasks of future capabilities.
- For a selected change, use `changes/active/<slug>/design/notes.md`. Link
  relevant shared decisions. Skip roadmap files for a single change. Identify
  the smallest meaningful result, what carries forward and what stays on
  the roadmap. Identify what can safely merge into `main` before the full
  feature is available. Separate the conditions for integration, user access
  and release. Explain which invariant forces any atomic cutover.
- For example, a read operation may serve an existing caller before a new
  editor ships. If an intermediate writer would break existing readers,
  keep that transition together. Use existing exposure controls where
  needed. Do not introduce temporary compatibility paths to force a split.

Use short lowercase slugs with internal hyphens. Resume supplied work in place.
Do not overwrite decisions, attach unrelated ideas, create empty packets,
switch branches, stage or commit.

Read `AGENTS.md` and the relevant parts of
[spec-driven development](../../../changes/spec-driven-development.md).
Load only architecture sections and directory guidance relevant to the current
question. Follow CodeGraph instructions when inspecting code. Use one
conversational agent by default; research does not require delegation or
invoking `$wyrd-advise`.

Maintain a concise current design, not a transcript. Start with this shape,
marking unknowns plainly and expanding sections only when useful:

```markdown
# <Change name>

Status: exploring

## Problem
## Desired outcome
## Constraints and non-goals
## Proposed architecture and end-to-end flow
## Evidence and rationale
## Decisions and alternatives
## Standards conflicts
## Open questions
## Handoff
```

Create supplemental research notes, diagrams, examples, or experiment results
only when they explain or substantiate this design. Link them from the notes;
do not precreate empty folders or duplicate evidence.

## Agree on the problem and outcome

Establish what happens today, who or what it affects, why it matters, and what
would be observably different after the change. Establish the starting state
from the relevant owners, consumers, tests, and governing authority. Record
what changes, what behavior and invariants carry forward, and what the user
explicitly defers. For new work, identify the existing boundaries it must fit.
For a refactor, state the structural outcome and the behavior callers will
continue to observe. Include the user's implementation idea when supplied.

When resuming, explain how the existing proposal serves the full goal.
Use the workload, success measures and decisions already supplied. Examples
and implementation order do not narrow the outcome. Record the agreed problem
and outcome through ordinary conversation. Revisit them if evidence changes.
Keep recommendations distinct from user decisions. Silence is not agreement.

## Design the architecture together

Start with the user's approach when supplied. Trace the current flow through
its owners, callers, tests and configuration. Identify the gap and propose
the simplest complete architecture that closes it. For new capabilities,
show how they fit the surrounding system and how existing callers benefit.

Research relevant systems, algorithms and prior work where the evidence
could change the design. Link repository symbols and primary sources near
the claims they support. Distinguish observations from estimates and untested
hypotheses. If evidence is missing, describe the experiment that would settle
the question. Design work alone does not authorize production edits or runs.

Walk the user through the proposed solution from real inputs to observable
results. Explain what each component owns, how its interfaces connect, where
data lives and how it moves. Choose data structures, algorithms, storage
layouts and execution strategies where they materially affect the outcome.
Explain how the design meets the expected workload, where time and memory
go, and which costs or limits remain. Use diagrams or sketches when helpful.

## Ask for design decisions

Ask only about decisions the available evidence and prior agreement leave
open. Include all four elements with every material interview question,
including follow-ups and multiple-choice prompts:

1. **Context** — Explain why the decision matters and what it affects.
2. **Options** — Compare viable approaches against the same goals and
   constraints. Explain the tradeoffs without inventing alternatives.
3. **Recommendation** — State which approach you recommend, why it fits
   and what evidence would change your recommendation.
4. **Question** — Ask the user for the specific decision that remains open.

Keep the question self-contained. A preselected option alone does not explain
a recommendation. The user decides. Update the notes after material discoveries
and decisions.

## Resolve material decisions in the design

For the selected change or shared boundary, trace each affected path.
Settle choices that affect correctness, resource guarantees, concurrency,
ownership, failure behavior or required proof, even inside private code.
As applicable, explain the following where relevant.

- which module and type own each capability, how sibling callers reach it
  and which superseded paths or flags the change removes;
- who creates, shares, isolates and releases state on success, cancellation
  and failure, and how errors reach the caller;
- which admission or reservation precedes allocation, what runs concurrently
  and which owner accounts for each event exactly once;
- where callers observe changed and preserved behavior, which checks reach
  those boundaries and how a plausible regression would be detected.

Identify conflicting test expectations and the decision needed to replace
or retire each one. Preserve coverage of continuing guarantees. Leave
scenario details to planning and executable tests and private choices to
implementation.

## Keep complexity earned

For each proposed component, abstraction, dependency, configuration option, or
operational mechanism, explain which agreed requirement needs it and why reuse
or a simpler approach is insufficient. Keep this explanation in the proposal
rather than creating another gate or checklist artifact.

Prefer deletion, existing owners, standard facilities, and installed dependencies
before new machinery. Separate complexity needed by the current problem or an
explicit constraint from flexibility for a hypothetical future. Leave the latter
out unless the user chooses it. Do not invent scale, extensibility, rollout,
or configurability requirements. Simplicity must still cover agreed failure
cases, security, tenancy, durability, and other required behavior.

## Challenge standards without changing them

Repository standards describe current constraints and may themselves be a
subject of design. Do not reject a potentially better proposal solely because
it conflicts with `AGENTS.md` or architecture guidance. Identify the exact rule
and source, explain the benefit and consequences of departing from it, and
leave the decision to the user. Continue exploring rather than treating the
conflict as a reason to end the design conversation.

Record the user's disposition: keep the standard, revise it, or leave the
decision open. Do not silently edit standards, claim an exception is approved,
or implement against a proposed exception. A choice to revise a standard is
input to the later authority update, not evidence that the update happened.
Permission to question standards does not override higher-priority instructions
or execution permissions.

## Finalize and hand off

When the user asks to finalize, reconcile the notes and relevant supplements.
The agreed solution, end-to-end implementation flow, material decisions,
constraints, limits and observable success must make sense without the
conversation. Check that the handoff identifies the outcomes that change, the
affected behavior that carries forward, and where both can be observed. Remove
stale or contradictory proposals. Keep the rationale for rejected approaches
when it is useful.

Set `Status: finalized` when the user agrees the proposal and no unresolved
decision would materially change the solution. If such a decision remains,
name it and keep `exploring`; ending a conversation does not make an incomplete
design ready for handoff. Do not reopen settled decisions or require another
round to resolve ordinary private coding choices. Record those choices as
implementation-owned. A resumed design returns to `exploring` while revised.

For an initiative or multi-change feature, return the shared design, roadmap
and recommended next outcome. Wait for selection before creating a child packet.
For a finalized change, return the notes path, agreed approach, connected
flow and proof, and any remaining private choices. Do not automatically invoke
`$wyrd-spec` or `$wyrd-plan`. The spec records the agreement for human approval;
planning uses both that approved contract and this design to write tasks.
