# Spec-Driven Development

Use the [skill map](../AGENTS.md#changes) to find the role the user
requested. Read the sections relevant to the decision at hand.

## Design to observable proof

Start with what the caller needs to do, where the current path falls short
and what would demonstrate success. Trace a real input through the existing
owner to the consumer. The smallest complete change may be a deletion, a
configuration change or a better use of an existing tool.

A packet carries decisions and evidence between people and agents. A
completed task list alone cannot establish that the result works. Each
role can challenge an inherited assumption, including one in approved
notes. Preserve agreed outcomes and constraints while correcting private
mechanics. Use [scope discipline](#scope-discipline) when the distinction
matters and [reuse evidence](#reuse-evidence-and-task-conflicts) before
introducing or repairing a new mechanism.

For planned changes, use [one packet](#change-artifact-lifecycle) through
design, approval, planning and [delivery](#delivery-sequence). Respect a
request for a single stage. For a decision-complete direct change, use
[bounded execution](implementation-execution.md#change-contract). Reuse
approved work without reconstructing earlier artifacts.

Choose evidence that would expose a failure at the affected boundary.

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

Separate the maintainer's outcome, constraints imposed by an authority,
and assumptions about how to achieve them. Keep a requirement only when
an explicit decision, authority or necessary consequence of the outcome
supports it. Explain material inferences before approval. A possible
future use, an example, a review suggestion or an existing implementation
carries no independent authority.

Settle behavior, ownership, safety, state lifetime, cost and required
proof where they affect acceptance. Leave reversible mechanics to the
writer. Stop elaborating when the outcome, limits and credible proof
are clear.

### Ambiguous wording

Resolve questions at their source. Continue independent work while a
material decision is open.

| What changed? | Who acts? |
|---|---|
| A private approach is unnecessary or a command is stale. | The writer simplifies within the owner or uses [equivalent verification](implementation-execution.md#equivalent-verification). Preserve required results and explicitly agreed constraints. |
| Task mechanics conflict with settled behavior. | Correct the task through `wyrd-plan` under the approved revision. Return `BLOCKED` if the conflict prevents safe progress. |
| Evidence challenges an approved approach or leaves behavior, ownership or required coverage unsettled. | Pause that part. Show the evidence, alternatives, tradeoff and smallest decision needed. Return to design for a changed approach. Use `SPEC_REVISION_REQUIRED` and obtain human approval through `wyrd-spec` for a material contract change. |

When an approach fails, stop the affected work. Explain the failure,
alternatives and recommendation. Get maintainer direction before a
redesign. Ordinary corrections within the agreed approach remain autonomous.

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

Ask what outcome the maintainer is approving, what must stay true, which
tradeoffs matter and what evidence could let a broken result pass. Have
the reader flag unsupported obligations, including a proposed mechanism
presented as necessary. For tasks, ask where a narrower check, reused
result, combined handoff or risk-isolating split would suffice.

Check findings against the actual owners. Correct the source, preserve
approval boundaries and disclose unresolved gaps. If a reader is unavailable,
perform the same check and disclose the limitation. This pass creates no
new record, verdict or approval step.

## Change artifact lifecycle

Start with the outcome the maintainer can approve and accept as a whole.
Check existing packets before opening another. Use only the levels needed.

| Scope | Decision | Example |
|---|---|---|
| Initiative | Which changes share direction and sequencing? | Improve delivery throughput |
| Feature | What can the user do? A feature may fit one change or span several. | Investigate verification results |
| Change | What belongs in one design, one approved spec and one integrated acceptance decision? | Restore trustworthy CI on the current codebase |
| Task | What coherent result can one writer deliver and a reviewer safely assess in one PR? | Restore locked tool installation |

Split packets when outcomes need separate approval and acceptance.
Keep interdependent work in the same packet and use [task boundaries](#task-contract)
for delivery. One task can deliver a whole change.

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

Design status is `exploring` until the user agrees and material choices
are resolved, then `finalized`. Record any conflict with a standard and
the maintainer's decision. Resolve necessary authority updates before
spec approval. Finalization grants no implementation authority.
The [spec](#specification-contract) records the agreed behavior. The
[plan](#task-contract) uses that revision and the finalized design.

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
first unfinished step for each task. Check the packet's delivery order
alongside `depends_on`. If the packet says to land and verify a slice first,
wait for that milestone before starting the later slices, even if they
need none of its outputs. Respect explicit stops and action permissions.
A task merge advances the plan. Only the complete change goes to integrated
acceptance.

The coordinator owns the integrated outcome, total delivery time and
avoidable complexity. Assign one writer per slice and an independent
read-only reviewer for the verified candidate. Retain the writer for
repairs. Both return without delegating. Use the
[delivery handoff](../.agents/skills/wyrd-deliver/SKILL.md#drive-the-outcome)
to pass the assignment and its constraints. Preserve commands and gates
explicitly required by the packet, repository or maintainer.

A delivery request covers local implementation, verification, review and
commits. Pushes, PR creation or updates, merges and deployment each need
authorization. Carry granted authority across handoffs and retries. Group
missing permissions into one request and continue authorized work.
Status requests are read-only. Honor explicit stops.

1. **Start from current `main`.** Choose a ready slice. Verify its required
   predecessors actually landed and their outputs still work at the starting
   revision. Identify the owner, consumers and proof. Land the first working
   consumer of a shared design before dependent rollout.
2. **Review locally.** The writer runs the affected checks. Have
   [`$wyrd-task-review`](../.agents/skills/wyrd-task-review/SKILL.md) check the
   exact candidate. [Record the verdict](#record-the-verdict-before-handoff)
   and resolve blockers before pushing.
3. **Publish after independent PASS.** Include the review entry with the slice.
   Inspect record edits and confirm the committed patch matches the reviewed
   work. Open one PR to `main` linking the task and proof. For fixes, repeat
   affected checks and independent review before updating the same PR.
4. **Merge the reviewed result.** Require [human approval](#merge-approval),
   respect repository protections and verify required checks pass on the
   final candidate. An explicit, time-limited exception can defer only
   the evidence named by its owner. Never bypass required checks or protections.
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
work. Run writers in parallel only for disjoint owners, contracts and
write sets with independent fixtures and checks in isolated worktrees.
Serialize coupled changes and shared packet edits. Check the
[runner's isolation guarantees](../TESTING.md#which-lane-do-i-run) before
scheduling around a shared resource. Stagger conflicting work without
inventing locks, queues or resource overrides. When builds, tests or
indexers saturate the host, defer new heavy work across worktrees while
independent editing and review continue. Recheck capacity and eligibility
as work finishes or blocks.

Pause only the affected work and its dependents when authority, inputs or
a material decision are missing. Follow [failure routing](implementation-execution.md#failure-routing)
and [remediation](#record-the-verdict-before-handoff). Never self-approve.

Judge improvements by time to the verified integrated result. Use existing
Git, task, review and CI evidence to compare similar work, including waits,
rework, reversions and escaped defects. Keep unknowns explicit. More PRs
or faster individual jobs alone cannot demonstrate a gain.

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

Record the agreement in the smallest form a maintainer can approve.
Link finalized design notes and relevant supplements. State the outcome,
exclusions, material decisions, constraints, guarantees between merges
and conditions for activation. Keep research and rejected proposals in
the design. Distinguish agreed implementation constraints from examples.

Give each obligation one stable local ID such as `REQ-001`. Keep the
spec ID, revision and status in frontmatter.

```yaml
---
id: SPEC-<slug>
revision: 1
status: draft
---
```

For each promise, name the starting condition, actor, trigger, consumer
and observable result. Include relevant failures and prohibited effects.
Link preserved guarantees to their owner. Leave scenarios and PR boundaries
to planning.

Use `draft`, `approved`, and `superseded` status. Only explicit human approval
moves a draft to approved. A material edit increments the revision and returns
the spec to draft. Resolve [material decisions](#scope-discipline) before
approval.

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

Name the outcome, current owner, missing behavior, input, consumer,
dependencies and exclusions. Link the design. A task should close a
real gap. Existing inputs and already-covered behavior need no new task.

Use one ordered acceptance list. Map each scenario to approved obligations
and describe the trigger, expected observation and concrete failure it
would catch. Include material refusals, variants and prohibited effects.
State which evidence already exists, what needs focused local proof and
what selected CI or integrated checks will establish. Apply
[verification scope](../TESTING.md#which-lane-do-i-run). For any broad
local run, identify the mandated gate or the distinct failure a narrower
check would miss. A shared prerequisite alone does not justify running
every downstream suite locally.

The writer chooses increments, tests and scheduling. A maintainer may
assign a specific independent example for a high-risk invariant. Add the
[execution record](implementation-execution.md#execution-record) to the
same list. Keep observation boundaries fixed. Add cases only for gaps in
approved obligations and cite them.

At authorized delivery the coordinator decides when a proposed task is
`ready`. Its inputs must exist and material decisions must be settled.
Return gaps to planning. A separate readiness review is optional. The
writer records task status in the packet, works on one `in_progress` task
and hands its pinned candidate to `review`. Only the coordinator's
confirmation of integration establishes `complete`. Use `superseded` for
replaced tasks. Keep review results outside the frozen candidate.

## Reuse evidence and task conflicts

Before proposing a new mechanism, trace what the current owner already
guarantees, including its callers and tools. Try removing the redundant
work or extending that owner. Where that falls short, identify the
specific failure, the evidence for it and the smallest responsibility
the new code must take on. Explain this at the decision point in the
existing work. Routine changes need no separate analysis document.

For example, if several test lanes repeat setup, first see whether their
runner can prepare compatible prerequisites once and invoke the existing
lane bodies. Build tools can still decide which inputs need rebuilding.
A second system for tracking freshness must address a demonstrated gap.
Check real consumers for stale outputs and unsafe overlap either way.

Apply this comparison again when the implementation reveals new state,
coordination, dependencies or lifetime management. A private file can
still create a new owner. Reusing individual calls inside a second
orchestrator leaves ownership duplicated. Writers can discard unnecessary
private mechanisms. Reviewers challenge duplication even when a task
suggested it. Route changed boundaries through [scope discipline](#scope-discipline).

## Test command precision

Follow [named tests](../TESTING.md#named-tests). Planning identifies existing
coverage and the gaps, required tier and owner. Implementation records the
actual covering execution once. Citing a test does not require a second run.

## Implementation and verification

Use [bounded execution](implementation-execution.md) for the writer's
decisions. Start with the smallest end-to-end change that can validate
the approach. Exercise it before extending it to more consumers. Reproduce
a defect first when practical. A setup failure cannot prove a regression.
Related cases may share one change and covering execution. Record what
actually ran without reconstructing test-first history.

Apply [test design](../TESTING.md#writing-a-test) and
[verification scope](../TESTING.md#which-lane-do-i-run). Check shared
machinery once at its owner and each distinct caller risk at the cheapest
tier that can observe it. For tooling, check orchestration directly and
use a focused real consumer for changed artifacts or wiring. Preserve
required journeys, negative cases, environments and mandatory gates.

## Review and remediation

Assign one reviewer independent of the writer. Add a specialist only for
a concrete risk. Reviewers inspect the actual diff, applicable authority,
affected consumers and evidence. They return their assessment to the caller
without editing the candidate or delegating.

First compare the delivered approach with the [existing owner](#reuse-evidence-and-task-conflicts).
Identify what would actually break if new machinery were removed. If a
second owner creates a conflicting guarantee, report that root cause
before proposing repairs inside it. Then verify caller behavior, including
failure paths. The same judgment applies to an assigned repair.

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

Distinguish missing evidence, suspected defects and failed design assumptions.
Request missing evidence alone when sufficient. For a suspected defect,
ask the writer during implementation or the reviewer after handoff whether
the trigger is reachable. Before assigning a repair, give the writer the
reachable trigger, governing requirement, expected and actual behavior and
supporting evidence. The writer fixes the cause across affected callers
and can correct defects found during implementation before handoff.
Repeat invalidated checks and independent review of the repair. Apply the
same rule to CI failures and human feedback.

When fixes keep adding guards around the same state or coordination,
revisit ownership before assigning another patch. If the approach has
failed, the cause remains unclear or redesign is needed, pause affected
work and present evidence, options and a recommendation to the maintainer.
Use [scope discipline](#scope-discipline). Continue unrelated authorized work.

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

These sources inform the workflow. Wyrd's [authority](#authority) governs
the decisions.

- [DORA on small batches](https://dora.dev/capabilities/working-in-small-batches/)
  connects early feedback with the ability to test assumptions and change course.
- [Google's engineering review guidance](https://google.github.io/eng-practices/review/reviewer/looking-for.html)
  treats unnecessary generality as a design issue in code and tests.
- [Evaluating AGENTS.md](https://arxiv.org/abs/2602.11988) found extra
  inference cost without consistent task success gains in the settings
  studied. Keep agent instructions specific to decisions they change.
- [OpenAI's harness engineering account](https://openai.com/index/harness-engineering/)
  describes short entry points that point to the owning repository guidance.
- [W3C on testable requirements](https://www.w3.org/TR/test-methodology/)
  informs observable criteria and traceability. [Architecture decision records](https://cognitect.com/blog/2011/11/15/documenting-architecture-decisions)
  inform concise records of decisions and their consequences.
