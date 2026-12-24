# Spec-Driven Development

Use this workflow for a change from intent through integration. For one
writer's execution and verification rules see
[implementation execution](implementation-execution.md).

## Design to observable proof

Start with [scope classification](#change-artifact-lifecycle). For a selected
change, proceed from design to specification, planning and verified delivery.

| Skill | Predecessor | Responsibility and handoff |
|---|---|---|
| `wyrd-design` | User intent and repository evidence | Settle the outcome, shared decisions and evidence for acceptance. |
| `wyrd-spec` | Finalized design and supplements | Record the agreement as a concise behavioral contract for human approval. |
| `wyrd-plan` | Approved spec and finalized design | Carry the agreed approach into cohesive tasks with real inputs, outputs, dependencies and proof. |
| `wyrd-deliver` | Approved change and planned slices | Deliver the packet in dependency order within the authorized scope. |

The spec owns behavior. Tasks map it to scenarios, writers add evidence
and reviewers check both against the delivered result. Only explicit human
approval changes the contract. Preserve valid evidence across handoffs.
The maintainer can request a single stage or authorize a sequence in one
instruction. Follow [delivery sequence](#delivery-sequence).

Existing approved packets remain authoritative; do not manufacture retroactive
design artifacts. Bounded direct instructions remain valid under
[implementation execution](implementation-execution.md#change-contract).

For any Wyrd change, establish what changes, what must still hold, and what
evidence would distinguish correct work from an incomplete change. Scale that
evidence to the claim and the affected boundary.

| Work | Proof to look for |
|---|---|
| New behavior | Exercise the normal consumer entry point. Observe the result, required side effects, and applicable failure or refusal. |
| Refactor | Verify affected caller behavior and check the intended structural outcome at its owner or build artifact. |
| Bug fix | Exercise the supported path that exposed the defect and assert the corrected outcome and relevant side effects. |
| Migration | Trace affected behavior across the cutover. Exercise preserved paths at the new boundary, including existing data or in-progress work where applicable. |
| Docs, tooling, or operations | Check the delivered artifact at the boundary where it is used, such as rendered output, a command's result and exit status, or an installed service. |

## Authority

Apply instructions in this order, for spec-driven changes and bounded direct
instructions alike:

1. current user instructions and explicitly approved outcomes;
2. applicable `AGENTS.md` files and every applicable architecture authority;
3. the approved change specification revision, when the work belongs to one;
4. ready tasks and validated repair assignments derived from that revision;
5. tests that express the mapped specification obligations;
6. repository conventions consistent with the authorities above;
7. local implementation preferences.

A defect against a settled contract calls for a correction. Only a material
change to that contract requires revision and renewed human approval.

## Scope discipline

Ground each promise in an explicit decision, governing authority or necessary
consequence of the agreed outcome. Explain necessary inferences before
approval. Planning and implementation can add scenarios for an existing
obligation. Cite it. Keep speculative improvements and unrelated drift out
of the change.

Settle decisions affecting observable behavior, ownership, persisted state,
safety and required proof. Leave reversible mechanics to the implementer.
Stop elaborating when the outcome, constraints and credible proof are clear.

### Ambiguous wording

Consult the approved spec and owning authority first. Resolve reversible
private coding choices autonomously. If reasonable interpretations change
observable behavior, required coverage, or a material boundary, report the
exact wording, competing interpretations, and smallest decision needed to the
caller; continue unaffected work. Correct unclear task wording through
`wyrd-plan` when the approved behavior is settled. An unresolved ambiguity in
approved behavior requires `SPEC_REVISION_REQUIRED` and explicit clarification
and approval through `wyrd-spec`. Repair wording at its source; do not preserve
a competing interpretation in an implementation ledger or review finding.

## Write for maintainer approval

Explain the problem, outcome, tradeoffs and limits before implementation
details. A maintainer should be able to decide from the packet alone.
Name the actor, trigger, result and failure prevented. Use an example when
it clarifies a decision. Put source and command references beside the claim
they support. Explain what the check observes and how it could fail.

Give each promise one ID and group equivalent examples. Preserve distinct
boundaries and failure cases. Leave private implementation choices open.

## Independent comprehension pass

Before handing off a new or materially revised spec or plan, use one
independent read-only reader for the packet. Provide the spec and any
proposed tasks together without the author conversation, code or intended
interpretation. Reuse an existing independent reader when possible.

Ask the reader to explain the change, tradeoffs, invariants, evidence and
approval decision from the text. Could a broken result pass? For tasks,
ask which handoffs could be combined, where a split would isolate risk,
and where existing proof or a narrower lane would suffice.
Report ambiguity and unsupported obligations without redesigning the work.

Check findings against the actual owners. Correct the affected wording and
dependencies only. Route changes to approved behavior through spec approval.
This pass creates no new record, readiness verdict or approval step. If an
independent reader is unavailable, perform the same check yourself and
disclose the limitation. Report any unresolved gap.

## Change artifact lifecycle

Start with the outcome the maintainer can approve and accept as a whole.
Check existing packets before opening another. Use only the levels needed.

| Scope | Decision | Example |
|---|---|---|
| Initiative | Which changes share direction and sequencing? | Improve delivery throughput |
| Feature | What can the user do? A feature may fit one change or span several. | Investigate verification results |
| Change | What belongs in one design, one approved spec and one integrated acceptance decision? | Restore trustworthy CI on the current codebase |
| Task | What coherent result can one writer deliver and a reviewer safely assess in one PR? | Restore locked tool installation |

Group work by the outcome and the evidence that establishes it. Split
packets when outcomes need separate approval and acceptance. Different
owners or dependencies can affect the [task boundaries](#task-contract)
within a packet. A change may take one task when that task
delivers the whole outcome.

For example, successful installation lets a runner start its command.
Recovery also needs correct workflow routing, complete coverage, timing
evidence and working nightly verification. Plan those slices together.
Later optimization has a different acceptance decision.

For broad work, keep shared decisions, constraints, material risks and the
migration strategy in `changes/initiatives/<slug>/design.md`. Keep a short
`roadmap.md` beside it with features, candidate changes, real dependencies,
status and the next recommended increment. A standalone feature spanning
several changes can use this same layout. Link approved architecture. Defer
detailed design of later changes. Roadmap entries grant no implementation
authority. A small feature can go straight to a change.

For the selected change, use `changes/active/<slug>/design/notes.md` for
the outcome, exclusions, flow, evidence and local decisions. Link relevant
shared decisions instead of copying them. Finalizing a roadmap settles shared
direction only. Only a finalized change goes to `$wyrd-spec`.

Design status is `exploring` or `finalized`. Finalize when the user agrees the
proposal and no unresolved decision would materially change the solution.
Stopping a conversation with such a decision open leaves it `exploring`;
private coding choices need not be settled. Finalization grants no
implementation authority. Design may propose changes
to repository standards, recording the exact conflict and the user's decision
without silently changing authority. Required authority updates must be
resolved before spec approval.

`wyrd-spec` consumes the finalized notes and relevant supplements to record the
agreement without redesigning it. `wyrd-plan` reads both the approved spec and
the design to decompose the selected approach into tasks. Distinguish explicit
decisions from illustrative sketches and private suggestions. Revalidate claims
only where they matter to the current handoff; missing material decisions
return to design. The approved spec remains the behavioral contract.

Keep one tracked packet in the repository throughout the change. Include
the approved packet in the first slice PR or land it earlier when several
independent slices need it. Keep it on `main` between merges. Update only
the relevant task and review entries with each slice. No separate planning
PR is required.

Use the following layout for a selected change. Add files only as needed.

```text
changes/active/<slug>/
|-- design/notes.md
|-- spec.md
|-- tasks/TASK-001-<name>.md
`-- review.md
```

Keep the current task verdict and any integration findings in `review.md`.
Update the relevant entry in place. Link the PR to the task and evidence.
Use Git and PR history for earlier detail. Existing packets can keep their
current locations and explicit proof requirements.

## Delivery sequence

Use trunk-based development. Each independently safe slice goes from a
short-lived branch to `main` in one PR. Keep `main` buildable and safe to
deploy after every merge. A shared release date does not justify a feature
integration branch. Preserve explicit existing delivery constraints. Resolve
an incompatible cutover in design before changing the approved sequence.
Do not migrate existing branches or rewrite history implicitly.

Use [`$wyrd-deliver`](../.agents/skills/wyrd-deliver/SKILL.md) to coordinate
the whole packet by default. Named tasks limit the scope. Resume from the
first unfinished step for each task, respecting dependencies, explicit stops
and action permissions. A task merge advances the plan. Only the complete
change goes to integrated acceptance.

The coordinator assigns one writer per slice and an independent reviewer.
Retain the writer for fixes. Workers return without delegating. Status
requests are read-only.

Staging, commits, pushes, PR creation or updates, merges and deployment
each need authorization, which can be given together. Honor the stopping
point without asking again for covered actions. Implementation alone ends
at evidence handoff. Report pending actions when authority ends.

1. **Start from current `main`.** Choose a ready slice. Verify its required
   predecessors actually landed and their outputs still work at the starting
   revision. Identify the owner, consumers and proof. Land the first working
   consumer of a shared design before dependent rollout.
2. **Review locally.** Run the affected checks. Have
   [`$wyrd-task-review`](../.agents/skills/wyrd-task-review/SKILL.md) check the
   exact candidate. [Record the verdict](#record-the-verdict-before-handoff)
   and resolve blockers before pushing.
3. **Publish after independent PASS.** Include the review entry with the slice.
   Inspect record edits and confirm the committed patch matches the reviewed
   work. Open one PR to `main` linking the task and proof. For fixes, repeat
   affected checks and independent review before updating the same PR.
4. **Merge the reviewed result.** Require [human approval](#merge-approval),
   respect repository protections and verify required checks pass on the
   final candidate. The temporary
   [CI recovery policy](initiatives/test-gate-runtime/design.md#temporary-ci-recovery-policy)
   governs pre-existing failures during Stage 1. Never bypass required checks.
   If the merge with current `main` changes the patch or its assumptions,
   recheck and review the affected behavior. Recording evidence alone
   preserves source approval.
5. **Confirm integration.** Match the landed patch and evidence on `main`
   to the reviewed PR, including squash or rebase merges. Only then start
   dependent work. Continue with the next authorized slice.
6. **Accept the change.** Keep the packet active until all slices have
   merged and [final verification](#final-change-verification) passes.
   Release and deployment remain separate decisions.

As capacity opens, start eligible work while other slices await review,
CI or approval. Favor work that unblocks the longest remaining chain.
Bound concurrency by available writers, review and build capacity. Check
actual write sets, contracts, fixtures and test resources against active
work. Run independent writers in isolated worktrees with disjoint owners,
contracts and write sets. Serialize coupled changes and shared packet edits.
If only a test fixture or build resource is shared, serialize just the
operations using it. In particular, run Cargo commands sharing a checkout
or target one at a time. Writers can continue independent edits meanwhile.
Recheck eligibility after each merge or blocker.

Stop the affected slice and its dependents at missing authority, unresolved
dependencies or a required maintainer decision. Continue other
independent work within the authorized scope. Explain the failed assumption,
evidence and options before changing approach. A new design needs maintainer
direction and any material spec change needs renewed approval. Never self-approve.

Assess elapsed time from implementation start to integrated acceptance.
Use existing task, Git, review and CI evidence to distinguish dependency,
review and CI waits from active work and rework. Compare similar changes
alongside first-pass rates, reversions and escaped defects. Leave unknown
durations unknown. PR counts and dependency depth alone cannot establish
a speedup. Use these observations without adding quotas or gates.

### Merge approval

A repository maintainer who personally merges a reviewed PR gives human
approval through that action, even without a separate GitHub approving
review. This applies only to the revision they merged. Independent local
review, required checks and enforced branch protections still apply.

An agent needs explicit merge authorization and must satisfy GitHub's
review requirements before merging. Using a maintainer account does not
let an agent supply human approval or bypass protections.

### Completion

After final PASS on `main`, the caller invokes
[`$wyrd-complete`](../.agents/skills/wyrd-complete/SKILL.md).
Replace only the accepted packet with `changes/completed/<year>/<slug>.md`.
Summarize intent, approved revisions, decisions, rationale, lasting constraints,
acceptance evidence and landed PRs or commits. Link current authorities and
update initiative references. Leave review history in Git and the PRs.

When authorized, publish the record and retirement in a small documentation
PR from the reviewed trunk revision. Check the record edits without repeating
product review. Never push directly to `main` or rewrite history.

## Specification contract

A specification records the finalized design's intent, constraints, material
decisions, externally observable behavior and required system boundaries.
Preserve settled implementation constraints without promoting illustrative
private suggestions into requirements. Link the design and relevant supplements
and summarize the agreed flow; keep supporting research in the design. Missing
material decisions return to design rather than being invented during conversion.
Ordinary implementation mechanics remain open.

Use stable local obligation IDs such as `REQ-001`, `INV-001`, and `AC-001`
for traceability; do not require separate families for the same promise. Keep
spec ID, revision and status:

```yaml
---
id: SPEC-<slug>
revision: 1
status: draft
---
```

For each promise, name the starting condition, actor, trigger, consumer
and observable result. Include relevant failures and prohibited effects.
Link preserved guarantees to their owner. State exclusions, settlement
of material constraints and any unresolved decisions in a draft. Specify
the required observation, leaving scenarios and PR boundaries to planning.

Use `draft`, `approved`, and `superseded` status. Only explicit human approval
moves a draft to approved. A material edit increments the revision and returns
the spec to draft. An approved spec has no unresolved material decision as
defined in Scope discipline; it need not settle ordinary implementation choices.

## Task contract

Plan for the time to deliver the whole approved change safely. Group
work that shares an owner, implementation context and verification.
Keep the contract, first real consumer and proof together. Land a working
path before dependent rollout. Each task must leave a usable, deployable
revision that one writer can implement and one reviewer can assess.

Split when separate delivery unlocks useful work, isolates a meaningful
risk or makes the change substantially easier to review. Weigh that gain
against repeated investigation, builds, review, CI and merge waits. A
safe intermediate state alone is insufficient reason to open another PR.
Use checkpoints within one task for closely coupled steps. Judge scope by
complexity and risk without line, time or task-count quotas. Respect
explicit maintainer limits and return release scope changes to design.

For multiple tasks, use the existing plan to show what each dependency
supplies, which shared writes or resources constrain parallel work and
which checks need the combined result. Keep scheduling conflicts separate
from implementation dependencies. Inspect long dependency chains and
shared bottlenecks for avoidable handoffs. Explain non-obvious boundaries
briefly where they matter. Reference shared decisions and proof once.

Use compact metadata for each task.

```yaml
---
id: TASK-001
kind: implementation
status: proposed
spec: SPEC-<slug>
spec_revision: 1
requirements: [REQ-001, INV-001, AC-001]
depends_on: []
---
```

Describe the outcome, owner, missing behavior, design reference and
exclusions. Name the actual input, where it comes from, the consumer and
any predecessor output needed. Do not create a task for an existing input.

List scenarios in order, mapping each to approved obligations. Include
the starting state, real trigger, expected result, prohibited effects and
assertion or observation that would expose a defect. Identify the consumer
or artifact, proof tier, test owner, appropriate runner and applicable
gates. Cover required variants and failures without dictating test names
or a separate execution cycle per example.

Planning ends with testable scenarios. Implementation supplies the tests.
For a specific high-risk invariant the maintainer may assign an independent
example or test with known expected results. Review it with the task.

Maintain one acceptance list per task. During implementation add the
[execution record](implementation-execution.md#execution-record) in place.
Keep expected results and observation boundaries fixed. Add missing cases
only for existing obligations and cite them. Confirm downstream consumers
use actual predecessor outputs. Apply [verification scope](../TESTING.md#which-lane-do-i-run)
and [test design](../TESTING.md#writing-a-test).

Planning proposes tasks. At authorized delivery the coordinator marks a
task `ready` when it satisfies this contract, its inputs are available and
no material decision remains. Return gaps to planning. A separate readiness
review is optional. The writer works on one `in_progress` task and hands
its pinned candidate to `review`. The coordinator confirms integration
before treating the task as `complete`. Use `superseded` for replaced tasks.
Keep review results outside the frozen candidate.

## Reuse evidence and task conflicts

Identify the existing owner and missing behavior in each task; keep routine
references brief. When proposing new machinery or a changed ownership boundary,
compare the existing owner's complete workflow and explain why extending it
cannot appropriately satisfy the outcome. Leaf-call reuse inside duplicate
orchestration is insufficient. Private helper choices are not a symbol or file
allowlist, and routine changes need no capability-by-capability research table.

Implementers revalidate relevant reuse evidence before adding machinery; a
routine task need not contain a separate reuse map. Reviews independently
compare actual new machinery with existing owners even when a task prescribed
it. Correct private task conflicts through `wyrd-plan` under the same approved
spec; route material behavior or boundary changes through `wyrd-spec` and human
approval. Task compliance cannot waive stronger repository authority. Existing
review roles perform this comparison; no additional controller or check is
required.

## Test command precision

Follow [named tests](../TESTING.md#named-tests). Planning identifies existing
coverage and the gaps, required tier and owner. Implementation records the
actual covering execution once. Citing a test does not require a second run.

## Implementation and verification

`wyrd-implement` owns implementation increments and verification scheduling.
Acceptance scenarios define required coverage, not a mandatory execution order.
Choose the smallest useful increment. Reuse an existing test or write a
focused one, observe the expected failure when practical, make it pass,
then refactor and rerun affected checks. Repeat within the same task until
all cases have evidence. Related cases can share one increment. Reproduce
bugs before fixing them where practical. Avoid temporary production scaffolding
merely to obtain a failing test for new APIs or SDK projections.

Follow [verification scope](../TESTING.md#which-lane-do-i-run) for the
smallest complete set. Keep required journeys, negative paths, tenancy and
language-boundary proof intact.

Record actual results and any observed pre-fix failure. Setup and
compilation failures cannot establish a behavioral regression. Reuse valid
proof for already-correct work. Keep any explicitly assigned independent
checks. Do not reconstruct test-first history or require separate test
approval.

## Review and remediation

Assign one reviewer independent of the writer. Add a specialist only for
a concrete risk. Reviewers inspect the actual diff, applicable authority,
affected consumers and evidence. They return their assessment to the caller
without editing the candidate or delegating.

An optional readiness review checks the [task contract](#task-contract)
before implementation. Return `READY` or `REVISE_TASKS` for the proposed
scope, dependencies and proof. Challenge avoidable handoffs, hidden write
conflicts, repeated checks and tasks too broad for safe review. Cite the
affected tasks and consequence. Flag missing inputs or material contract
decisions separately. Readiness grants no implementation or merge authority.

Block only on a concrete defect, material contract or authority violation,
failed required check or missing proof of required behavior. Describe the
trigger, expected and actual result, impact and evidence. Group findings
by cause. Keep preferences and speculative improvements advisory. If only
a run is missing, request that run. Ask for a new test only when existing
coverage misses a specific failure or required boundary.

| Verdict | Decision |
|---|---|
| `PASS` | Required behavior has credible evidence and no blockers remain. |
| `FIX_REQUIRED` | Return the confirmed defect or evidence gap to the writer. |
| `SPEC_REVISION_REQUIRED` | Resolve a material contract ambiguity or boundary change with the maintainer. |
| `BLOCKED` | Name the missing prerequisite or maintainer decision needed to continue. |

### Record the verdict before handoff

The caller records the reviewed revision, verdict and open findings in
`review.md`. Update the same entry as findings close. Link the PR to it.
For direct work without a packet, use the existing handoff.

Fix confirmed defects at their cause. Rerun affected checks and have the
independent reviewer verify the fix and affected consumers. Reuse valid
evidence. Apply the same rule to defects found in CI or human review.
Route infrastructure failures to their owner.

If fixes repeatedly fail, the cause remains unclear or a design decision
is needed, pause the affected work. Give the maintainer the evidence,
options and recommendation before trying another approach.

## Final change verification

Run [`$wyrd-change-review`](../.agents/skills/wyrd-change-review/SKILL.md)
only after every slice has landed on `main`. Match the approved obligations
to the merged results and existing proof. For a single unchanged slice,
confirm the merge and reuse its independent verdict. For multiple slices,
check how they work together and any intervening changes affecting the
outcome. Run only missing or invalidated [checks](../TESTING.md#which-lane-do-i-run).

If a defect remains, keep the packet open and follow the same
[repair rules](#record-the-verdict-before-handoff). Deliver any correction
through a focused PR from current `main`. Verify the affected result after
merge. Final PASS leads to [completion](#completion).

## Primary grounding

These sources inform the workflow but do not override Wyrd authority:

- [Rust RFC template](https://github.com/rust-lang/rfcs/blob/main/0000-template.md)
  — summary, motivation and guide-level examples before reference-level detail;
- [Kubernetes KEP template](https://github.com/kubernetes/enhancements/blob/master/keps/NNNN-kep-template/README.md)
  — reader-facing proposal and goals, separate design details, test plan and
  production-readiness questions;
- [GitHub Spec Kit specification template](https://github.com/github/spec-kit/blob/main/templates/spec-template.md)
  — plain-language scenarios, independently testable outcomes and measurable
  success criteria; Wyrd retains its own verification and journey rules;
- [Kent Beck, Canon TDD](https://newsletter.kentbeck.com/p/canon-tdd) — one
  scenario and one Red-Green-Refactor cycle at a time when using TDD;
- [Martin Fowler, Test-Driven Development](https://martinfowler.com/bliki/TestDrivenDevelopment.html)
  — test sequencing and refactoring discipline;
- [W3C, A Method for Writing Testable Conformance Requirements](https://www.w3.org/TR/test-methodology/)
  — stable requirements and requirement-to-test traceability; and
- [GitHub Spec Kit](https://github.github.com/spec-kit/) — separation of
  specification, technical planning, tasks, and implementation;
- [GitHub Spec Kit, Spec Persistence](https://github.github.com/spec-kit/concepts/spec-persistence.html)
  — explicit separation of durable specifications from disposable derived
  plans and tasks; and
- [Michael Nygard, Documenting Architecture Decisions](https://cognitect.com/blog/2011/11/15/documenting-architecture-decisions)
  — concise durable records for material decisions and rationale.
