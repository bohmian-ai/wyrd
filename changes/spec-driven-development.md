# Spec-Driven Development

This file defines Wyrd's human-approved, spec-driven development workflow and
its verification discipline for change specifications, implementation
tasks, task review, remediation, and final change verification. Execution
discipline for one task is in
[implementation execution](implementation-execution.md).

## Design to observable proof

Start with [scope classification](#change-artifact-lifecycle). For a selected
change, proceed from design to specification, planning and verified delivery.

| Skill | Predecessor | Responsibility and handoff |
|---|---|---|
| `wyrd-design` | User intent and repository evidence | Identify scope, settle shared decisions and select a deliverable change. |
| `wyrd-spec` | Finalized design and supplements | Record the agreement as a concise behavioral contract for human approval. |
| `wyrd-plan` | Approved spec and finalized design | Carry the agreed approach into cohesive tasks with real inputs, outputs, dependencies and proof. |
| `wyrd-deliver` | Approved change and planned slices | Coordinate authorized implementation, local review, repairs and integration on `main`. |

Each stage preserves its predecessor's agreement and adds only the detail
needed for its responsibility. Surface missing material decisions in the
design conversation instead of silently supplying them. If the approved
contract changes, revise the spec and obtain renewed approval before affected
work proceeds. Ordinary private coding choices remain implementation-owned.

The approved spec defines each behavioral requirement once. Tasks reference
those requirements and define scenarios that exercise them; implementation
adds execution evidence to those scenarios. Review independently checks the
requirements, scenario coverage, implementation, and evidence. Neither a task,
a test, an implementation note, nor a review finding creates product authority.
The maintainer can request a single stage or authorize a sequence in one
instruction. Follow [delivery sequence](#delivery-sequence).

Existing approved packets remain authoritative; do not manufacture retroactive
design artifacts. Bounded direct instructions remain valid under
[implementation execution](implementation-execution.md#change-contract).

For any Wyrd change, establish what changes, what must still hold, and what
evidence would distinguish correct work from an incomplete change. Scale that
evidence to the claim and the affected boundary. Use the existing artifacts and
review stages for the work in scope.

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

Tests and code never silently redefine an approved specification. When a task,
test, repository discovery, or implementation conflicts with a requirement,
invariant, public behavior, material constraint, or required system boundary,
stop and route the conflict through a specification revision and renewed human
approval.

## Scope discipline

Every requirement must come from an explicit user decision, an applicable
repository authority, or behavior strictly necessary to make the agreed
outcome correct. Explain necessary inferences where they arise; no separate
provenance ledger is required. A useful improvement or conceivable failure
mode alone does not authorize an obligation. Keep optional proposals outside
requirements until agreed.

Resolve inferred behavioral promises during specification, before approval.
Planning and implementation may derive scenarios needed to prove an existing
promise, but may not infer additional promises from an outcome label. Cite
the existing requirement or governing authority for a discovered coverage gap.

Planning may decompose approved obligations and identify their necessary work;
it may not add guarantees, supported cases, interfaces, operational features or
acceptance obligations. Newly discovered material needs return to design, then
specification and human approval when the approved contract must change.
Existing repository safeguards remain mandatory. Reference
their relevant consequences without restating policy as new change requirements.

Resolve decisions that materially change the agreed outcome, public or
persisted contract, required ownership, or safety boundary. Ordinary reversible
implementation decisions remain implementation-owned. Resolve repository
contradictions only when they prevent specifying or delivering this change
correctly; report unrelated documentation drift separately.

Stop elaborating when the agreed outcome, affected owner, material constraints
and credible verification are clear. Do not fill categories, templates or
scenario lists with additional scope.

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

Specs and tasks serve two readers: the maintainer deciding what to approve and
the agent executing the approved work. A maintainer must understand the change,
its limits and its proof without reading the conversation or implementation.
Execution completeness and maintainer comprehension are both required.

Lead with the problem and proposed behavior. Use one concrete before/after
example when it makes the change easier to understand. Explain the approach,
why it was chosen, and its material costs before introducing detailed contracts,
source symbols or commands. For an internal change, explain the effect on the
system or its contributors; do not invent a user story for mechanical work.

- Name the actor and action: who reads, writes, refuses, retries or releases
  something. Define specialist terms when first needed, keeping the precise
  domain name once explained.
- Give each requirement or invariant one principal promise. State the failure
  it prevents. Separate independent promises rather than packing migration,
  concurrency, tenancy and cleanup into one long obligation.
- Explain verification as an observation: what situation is exercised, what
  must happen, and what result would show a violation. A command or test name
  alone does not explain the proof.
- Describe the situations needed to establish the agreed behavior. Group
  equivalent cases when useful; do not expand the supported cases while
  elaborating acceptance or repeat the same promise as several scenarios.
- Keep IDs in metadata and one requirement-to-proof mapping. Use descriptive
  names in prose; an acceptance criterion must explain success without making
  the reader chase IDs through several sections.
- Put useful source references and verification commands after the behavioral
  explanation. Record them once. Implementation discovers private mechanics
  and records actual execution evidence; planning need not predict them.

A compact proof table can connect the decision to its evidence:

| Rule | Failure prevented | Verification and expected result |
|---|---|---|
| Replaying an acknowledged batch does not insert its rows again. | A transport retry duplicates evidence. | Submit the same batch twice through the real client; the second acknowledgement succeeds and the query returns the original row count. |

This is an illustrative row, not a new product requirement. Technical detail
is welcome when it explains a decision, boundary or failure; readability does
not justify removing constraints, weakening proof or prescribing private code.

## Independent comprehension pass

Before handing a new or materially revised spec/task packet to the maintainer,
obtain one bounded, read-only comprehension pass. Review the current spec and
all proposed tasks together when tasks exist; a spec-only handoff reviews only
the spec. Reuse a reader in an already-running document/readiness review when
it can perform this pass independently. Otherwise use one independent reader;
do not create a reviewer per task or another approval workflow. Recheck changed
explanations and their dependencies without rereviewing unchanged material.

Give the reader the packet without the author conversation, code or intended
interpretation. Ask it to explain, citing the relevant sections:

1. What problem is fixed, and what behavior changes?
2. Why this approach, and what costs or limits remain?
3. What must never happen, and why does each important invariant matter?
4. What does each important proof exercise and assert? Could a plausible
   incomplete implementation or a test that skips the required boundary pass?
5. What exactly is the maintainer being asked to approve or decide?

For proposed tasks the same reader also checks scope and test reuse.

- What work or prescribed mechanics could be removed while preserving the
  approved behavior and mandatory safeguards?
- Which outcomes can be implemented, verified and committed separately?
  What would break at the proposed split if they must stay together?
- Which proposed tests or lanes duplicate coverage described in the packet?
  What distinct failure, required boundary or environment does each addition cover?

The planner checks these observations against the actual owners and tests,
splits separable work and removes unjustified requirements before handoff.
Keep necessary cases with their owning slice. Use the existing acceptance list.

The reader reports missing explanations, ambiguous interpretations,
contradictions and obligations without a source in the agreement or applicable
authority. Repairs clarify or remove unsupported scope; new material needs
follow spec approval. The reader does not redesign the system, run verification
or reject wording for subjective style preferences. The author repairs the documents
before handoff and checks that the repair preserves their technical meaning.
Meaning-changing discoveries follow the existing spec approval rules.

This pass adds no readiness status, durable review artifact or human approval
round. Report any remaining comprehension gap in the existing handoff. If an
independent reader is unavailable, disclose that limitation and perform the
same author check; never claim independence for a self-review.

## Change artifact lifecycle

Classify scope before opening a packet. These are decisions about scope,
not four mandatory document levels.

| Scope | Example | Output |
|---|---|---|
| Initiative | Rebuild the console | Shared architecture and roadmap for several features |
| Feature | Investigate verification results | User capability, possibly spanning several changes |
| Change | Find verification executions | Smallest useful, independently safe outcome for one spec |
| Task | Apply filters consistently to results and counts | One independently mergeable slice, normally one PR to `main` |

Ask what could deliver value, be verified and shipped independently, which
owners can change separately, and whether failure in one area should block
another. Split independent outcomes. Keep an atomic change together when a
real contract, safety invariant or cutover demands it. Explain that dependency
and distinguish safe merges from customer release conditions. State what
callers can use after each material transition. Keep unfinished behavior
inaccessible through existing boundaries. Never invent a compatibility
path or feature flag to force a split.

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

The spec owns promises. Each task owns one acceptance list with current proof.
Use `review.md` for compact current verdicts by task and any integrated fixes.
Update the relevant entry in place. Keep stable finding IDs, round count,
candidate references, remaining gaps and short closure references. Preserve
unrelated entries and uncommitted evidence. Use Git history for superseded
detail once recorded. Do not require extra ledgers, copied diffs, per-file
manifests or a new set of reports for each round. Existing packets can keep
their current locations and explicit proof requirements.

## Delivery sequence

Use trunk-based development. Each independently safe slice goes from a
short-lived branch to `main` in one PR. Keep `main` buildable and safe to
deploy after every merge. A shared release date does not justify a feature
integration branch. Preserve explicit existing delivery constraints. Resolve
an incompatible cutover in design before changing the approved sequence.
Do not migrate existing branches or rewrite history implicitly.

Use [`$wyrd-deliver`](../.agents/skills/wyrd-deliver/SKILL.md) to coordinate
a change or named subset. The coordinator is the caller for the sequence.
It assigns one writer per slice, retains that writer for ordinary fixes and
assigns independent read-only reviewers. Workers return to the coordinator
without launching other workers. Resume from existing verdicts, task evidence,
Git and PR state. A status request is read-only.
Staging, commits, pushes, PR creation or updates, merges and deployment
each need authorization, which can be given together. Honor the stopping
point without asking again for covered actions. Implementation alone ends
at evidence handoff. Report pending actions when authority ends.

1. **Start from current `main`.** Choose a ready slice. Verify its required
   predecessors actually landed and their outputs still work at the starting
   revision. Identify the owner, consumers and proof. Land the first working
   consumer of a shared design before dependent rollout.
2. **Review locally before pushing.** Run the affected checks and commit the
   verified slice when authorized. Run `$wyrd-task-review` on that immutable
   candidate. Use [combined review](#final-change-verification) for an eligible
   single-task change. Without a commit, use standalone working-tree review.
   [Record the verdict](#record-the-verdict-before-handoff) before handoff.
   Resolve blockers locally under the [repair limit](#review-and-remediation).
3. **Publish only after PASS.** Commit the standalone review entry with the
   reviewed source reference. For a working-tree PASS verify the committed
   patch matches the reviewed source. Combined PASS uses the completion
   payload instead. Inspect record-only edits and confirm the source still
   matches before pushing. Open one PR to `main` linking the task and proof.
   For a repair after publication, run affected checks and independent closure
   review locally before updating that PR. Apply the same rule when a new
   trunk revision changes the patch or invalidates its assumptions.
4. **Merge the reviewed result.** Require independent PASS, all applicable
   checks green on the final PR revision and repository approvals. Compare
   the proposed merge with the reviewed patch and current `main`. If the
   source or its assumptions changed, repeat affected checks and independent
   review of the delta and its consumers. Reuse unaffected evidence. An
   evidence-only update preserves source approval when the reviewed inputs
   are unchanged. Never bypass required checks.
5. **Confirm integration.** Verify the merged PR and resulting commit on
   `main` contain the accepted change and evidence. Use the PR and Git
   history for the mapping, including squash or rebase merges. A local
   commit, open PR or task PASS alone cannot unblock a dependent task.
   Continue with the next authorized ready slice.
6. **Accept the change.** After all slices land, perform [final verification](#final-change-verification)
   when authorized, unless already combined. Keep the packet active until
   final PASS. Update any roadmap with the completed record and actual
   delivery evidence. Release and deployment remain separate decisions.

Parallelize only independent slices with disjoint owners, contracts and
write sets, independent fixtures and checks, and isolated worktrees. Each
gets its own PR. Serialize coupled changes, shared packet updates and Cargo
commands sharing a target. Re-evaluate dependencies as other PRs land.

Stop the affected slice and its dependents at missing authority, unresolved
dependencies, required redesign or the remediation limit. Continue other
independent work within the authorized scope. Explain the failed assumption,
evidence and options before changing approach. A new design needs maintainer
direction and any material spec change needs renewed approval. Never self-approve.

To assess delivery, use existing PR, review, Git and CI timestamps to track
first commit to PR, PR to merge, check duration, first-pass rate, repair
counts and merge frequency alongside reversions and escaped defects. Keep
unmeasured time unknown. Use these signals to improve the workflow without
creating quotas or new gates.

A `PASS` verdict from `$wyrd-change-review` automatically invokes
`$wyrd-complete` in the same workflow turn. Completion condenses durable context
to one tracked record and removes the active packet:

```text
changes/completed/<year>/<slug>.md
```

The completion record preserves intent, accepted behavior, lasting invariants
and constraints, material decisions and rationale, approved revisions or
deviations, requirement-to-evidence closure, delivery references, and links to
the current architecture authority. It does not preserve task checklists,
Red-Green mechanics, review conversation, command transcripts, worktree state,
or agent scheduling.

When a packet contains design notes or supplements, completion also preserves
lasting rationale consistent with the approved spec and shipped behavior.
Exploratory proposals are not shipped facts. Condense useful context into the
completed record and avoid links to design files that will be deleted with the
active packet.

Current architecture remains authoritative. Completion verifies that every
lasting contract or material design change is already reflected in its owning
architecture or product documentation; it never invents those updates during
cleanup. A missing or contradictory authority update routes to remediation.

Include the reviewed completion edits in the same PR for combined review.
If a later edit invalidates acceptance before merge, the caller restores
the reviewed packet and withdraws the superseded closure edits before
resuming review. Preserve unrelated changes and the repair history.
For changes already merged, return the record and packet retirement as a
small documentation PR from the reviewed trunk revision when authorized.
Review closure edits without repeating product review. Never push directly
to `main` or rewrite history to retire a packet.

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

Default to the problem and agreed outcome, required behavior and exclusions,
applicable constraints and material decisions, and acceptance observations.
Describe each promise once. Add definitions, alternatives, detailed contracts
or rationale only when they explain an actual material choice. Record material
revisions briefly and identify unresolved material decisions in drafts.

For each behavioral requirement, state the relevant starting conditions, actor
or trigger, and observable result or state transition. Include failure behavior
and prohibited side effects where they are part of the agreement. Specify the
consumer or artifact when it determines what can establish the claim. Link
affected guarantees that carry forward to their governing source. Define
material terms such as completion or visibility; do not substitute an outcome
label such as "supports retries" for a promise a scenario can falsify.
Acceptance observations reference requirements rather than redefining them.

Address failure and edge behavior, security, tenancy, durability, performance,
compatibility, concurrency and persistent formats only where the change affects
them. Touching an area does not authorize new guarantees for it. Use the
maintainer-approval guidance above without mandatory boilerplate headings.

Do not prescribe private function signatures, module boundaries, data
structures, algorithms, internal APIs, persistence mechanics, or concurrency
mechanisms unless the user explicitly makes one a material constraint or an
architecture authority already fixes it.

Use `draft`, `approved`, and `superseded` status. Only explicit human approval
moves a draft to approved. A material edit increments the revision and returns
the spec to draft. An approved spec has no unresolved material decision as
defined in Scope discipline; it need not settle ordinary implementation choices.

## Task contract

`wyrd-plan` derives implementation tasks from an approved spec revision and
the finalized design, carrying forward the selected implementation approach.
Each task delivers one independently verifiable outcome. Split outcomes
whenever one can be implemented, tested, reviewed and committed safely
before the other, even within one owner, route family or release. Sequence
dependent outcomes. Keep the contracts, callers and proof needed to make
each slice work. Put a first working path before dependent rollout.

Estimate the handwritten change against a target of 300–800 lines. Smaller
tasks are fine. For a larger estimate, split the work unless a smaller
working slice would leave an invalid intermediate state. In that case,
explain in the task which invariant would break and what must land together.
For example, a writer and its reader may need to change together to keep
persisted data readable. That coupling does not extend to every feature
using those records. Never split mechanically by layer, file or line count.
Return changes in agreed release scope to design.

Each task identifies:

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

- task ID, implementation kind and status;
- approved spec ID and revision;
- mapped requirement, invariant, and acceptance IDs;
- outcome, scope, existing owner and missing behavior;
- the agreed approach and relevant design references;
- inputs and their actual sources, outputs and their consumers;
- an ordered acceptance scenario list mapped once to approved obligations;
- credible verification at the required test tier, with the test owner and
  existing runner and known selectors where useful;
- applicable owner lanes, boundary and format/lint checks;
- relevant exclusions and any real dependencies or material blockers.

Each task implements an agreed part of the flow: input and source → agreed
change → output and consumer → observable proof. Inputs come from existing
repository behavior or an identified predecessor task's output. Explain which
output a dependency supplies; do not add placeholder tasks for existing
capabilities or fabricate inputs to hide a missing connection.

Use the smallest readable structure and enough of the agreed approach to
execute without rediscovering the solution. Organize behavioral acceptance
scenarios around the delivered flow, required variants and failure cases. Each
scenario references its approved requirement or governing authority and states:

- starting state and real input, with its source;
- actor and action or trigger;
- expected result or state transition, and required absence of side effects;
- the actual consumer path or artifact, proof tier, owner, and runner when
  applicable; and
- assertions that distinguish correct from missing or incorrect behavior.

Include these details only as needed to make the scenario unambiguous. A
scenario defines coverage, not a mandatory implementation cycle or new
requirement.
Implementation may batch related scenarios around a cohesive change.
Leave exact new test names, private mechanics and useful refactoring to
implementation. Static or already-correct behavior needs appropriate proof,
not manufactured tests.

The planner fixes what must be observed independently of the implementation.
Planning ends with testable scenarios. It does not require a test patch,
baseline run, or approval of executable tests. The implementer writes or
extends tests alongside the behavior. For a specific high-risk invariant
such as tenant isolation or billing accuracy, the maintainer may assign an
independent example or test with known expected results. Keep that assignment
local to the invariant and review it with the completed task.

Maintain one acceptance list through planning and implementation. Implementers
add proof references and results to its existing entries, preserving required
cases without repeating the contract in an obligations ledger or a second
evidence table. Older packets may use their existing proof rows or bullets
without a rewrite. Record shared proof and commands once and reference them
from the entries they cover.

The scenario's expected behavior, required observation boundary, and assertions
remain fixed while evidence is added. Record the actual assertion or observation
location, covering command, result, tested revision, observed pre-fix failures
when available, and material limitations. A substitute must preserve the
required boundary, dependencies, and assertions. Record why it is equivalent
under [equivalent verification](implementation-execution.md#equivalent-verification).
Leave a required case open and record the blocker when its proof cannot be run.
If an existing requirement lacks a necessary scenario, add it with that
requirement reference. Keep the original promise and ID.

Proof exercises actual inputs and demonstrates the promised outputs. At
connected boundaries it establishes that the downstream consumer uses the
predecessor's output through the agreed path. Preserve the end-to-end
acceptance journey; disconnected fixtures alone do not prove the delivered flow.

A ready task meets the slice boundary above, covers its approved obligations
and leaves no material decision to the implementer. Remove prescriptions for
private mechanics unless the agreed design or an authority requires them.
Preserve required journeys, shipped surfaces and mandatory gates.

Apply [test design](../TESTING.md#writing-a-test) and
[verification scope](../TESTING.md#which-lane-do-i-run) in the existing
acceptance entries. Identify existing coverage, the failure it could miss
and the cheapest faithful proof for each gap. Share proof across criteria.
Each lane must cover a remaining risk, required environment or gate.

Task status moves through `proposed`, `ready`, `in_progress`, `review` and
`complete`. Use `superseded` when replaced. Review keeps the candidate,
requirements and scenario expectations immutable. Record review outcomes
outside the reviewed source. For final review use the returned verdict
without modifying the reviewed target.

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

Record actual execution results and available pre-fix failures against the
existing acceptance entries. Setup and compilation errors are not behavioral
RED. Already-correct behavior may use existing proof; static obligations need
appropriate non-runtime proof. Never manufacture RED history or production churn.
Per-scenario TDD compliance is not a required verdict, and production preceding
its failing test is not itself a violation under this workflow. Preserve prior
execution records honestly.

This workflow supersedes older packet instructions requiring preapproved
test patches, separate test-author handoffs or per-scenario RED/GREEN cycles.
Keep existing tests and findings. Verify them against the approved contract
and close applicable gaps during implementation. Preserve required behavior,
proof tiers and any explicitly assigned independent checks.

## Review and remediation

Follow the [authorized sequence](#delivery-sequence). The caller coordinates
phases and receives the verdict. Implementation cannot provide its own review.

Pre-implementation task readiness and post-implementation task correctness are
different reviews.

When requested, one independent reader checks one or more proposed tasks
against the [task contract](#task-contract). Check coverage, dependency
order, settled decisions and falsifiable scenarios. Use `REVISE_TASKS` for
missing or excessive work, including bundled outcomes, unjustified size
exceptions, redundant tests, unnecessary lanes or unjustified prescriptions
for private mechanics. Identify the smallest correction that preserves proof.
Return `READY` when the task meets the contract, `SPEC_REVISION_REQUIRED`
for material contract decisions or `BLOCKED` for unavailable review inputs.
A readiness review requires no executable candidate and grants no behavioral
approval. Recheck only the corrected wording and affected dependencies.

Review the first immutable task diff against assigned spec obligations,
architecture, actual callers and executable proof. Use one discovery reviewer
and one independent validator. Use one independent validator for closure.
Check the last fix, prior findings and affected seams, including sibling
transitions. Retain valid evidence. Reopen settled behavior only for a
documented impact, invalidated evidence or concrete new defect. Independently
confirm new blockers with a focused source check. Reserve wider audits for
integrated review.

Compare the actual diff with the approved scope. Treat unauthorized product
behavior and material violations of ownership rules as defects. Require
additional proof only for a specific missed regression or mandatory boundary.

Block only for a concrete supported-use regression, material violation of an
approved promise or authority, mandatory gate failure, or missing credible
proof of required behavior. Give the authority, trigger, actual and expected
result, consequence and evidence. Distinguish an evidence gap from wrong code.
Size alone, redundant verification, optional polish and hypothetical matcher
hardening cannot block. A recorder blind to forbidden traffic invalidates
a required budget measurement. A speculative alternative matcher alone does not.

Consolidate validated findings by cause in the current review entry. This
entry is the remediation assignment. Link the original task, identify the
owner, affected consumers and smallest observable closure condition. Update
evidence in the affected task. For integrated findings, link the affected
tasks, keep the shared finding and round count in the integrated entry, and
return to integrated review after the affected work is verified. Do not add
requirements or repeat settled acceptance text. Resolve ambiguity through
design and spec approval.

### Record the verdict before handoff

After review, the caller updates the same task or integrated entry in
`review.md` before returning, delegating a fix or changing sessions. In a
standalone invocation the invoking agent is the caller. Persist every verdict,
including `BLOCKED` and `SPEC_REVISION_REQUIRED`, with the reviewed revision,
round, open finding IDs and any decision needed to resume. Keep shared repair
history in one entry across task and integrated handoffs. The sole exception
is final PASS, which passes the verdict directly to completion without editing
the reviewed packet. If recording fails, stop and report the missing handoff.

On resume read the latest entry before acting. A stale committed verdict must
not override a newer local decision. Reconcile conflicting or missing repair
history before continuing. A blocked repair stays blocked until the maintainer
decides how to proceed. Never start a new round for a status check or retry
of the same handoff.

**Stop after two unsuccessful remediation rounds.** Initial discovery is
round zero. Each reviewed repair increments the count for that task or
integrated review, even if a different symptom appears. Local PASS preserves
the count. If required CI exposes a confirmed defect in that candidate,
reopen the same entry at its recorded round. A failed check alone consumes
no round. If the second repair fails review or its PASS is invalidated,
return `BLOCKED` with open findings before assigning any further fix.
No automatic third attempt or scope reset. The independent validator
traces the shared cause against the agreed architecture, distinguishing missed defects,
regressions, missing proof and scope drift. Report what failed, why and the
smallest viable options. Wait for the maintainer's decision before further
repairs or redesign. Record the decision and any newly authorized scope
with the disposition. A material contract change still requires
`SPEC_REVISION_REQUIRED` and renewed approval.

## Final change verification

For one task covering the complete change, combine task and change review
on the pinned local candidate before publication when final review is authorized.
Require a committed candidate, independent validation and applicable
integrated checks. Return both decisions together. If task review already
passed, reuse it and check the remaining obligations. A task-only PASS never
authorizes completion.

If changed source or a confirmed CI defect invalidates combined PASS before
merge, restore the active packet locally from the reviewed commit, even if
the PR head is unchanged. Withdraw only the matching pending completion
edits. Reopen the integrated entry with its finding history and the last
reviewed round. Apply the repair limit before assigning work. Repeat affected
review and completion before publishing a corrected candidate.

For a change already integrated, pin a `main` commit containing all slices
and the active packet. Trace each task from its reviewed revision through
the actual PR diff to the result on `main`. Include later changes affecting
the same behavior or proof. Exclude unrelated intervening work. A single
diff across the entire time window cannot establish which patches belong
to the change. Reconcile the approved obligations once against this
integrated state. Reuse unaffected proof and apply [verification scope](../TESTING.md#which-lane-do-i-run).
For a defect found during final review after merge, keep the packet open
and route a focused fix through a new PR from current `main`. Preserve the
existing finding and repair count. Resume on the corrected trunk revision.
Use specialists for concrete cross-boundary risks. Both review levels return
`PASS`, `FIX_REQUIRED`, `SPEC_REVISION_REQUIRED` or `BLOCKED` and follow the
same remediation limit. Preserve the count across combined and separate
reviews of the same repair.

Final review never edits its subject. The caller
[records non-passing outcomes](#record-the-verdict-before-handoff) after review.
A final PASS immediately hands the validated payload to `$wyrd-complete`.
Completion grants no Git or deployment authority.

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
