# Spec-Driven Development

This workflow covers human approval, planning, implementation, review,
remediation and final verification. See [implementation execution](implementation-execution.md)
for the rules governing one task.

## Design to observable proof

The normal authoring flow is `$wyrd-design` → `$wyrd-spec` → `$wyrd-plan` →
acceptance review → implementation → candidate review → change review.
Use the existing Markdown packet and approval process.

| Skill | Predecessor | Responsibility and handoff |
|---|---|---|
| `wyrd-design` | User intent and repository evidence | Settle the solution, implementation flow, material decisions and observable success in finalized notes and useful supplements. |
| `wyrd-spec` | Finalized design and supplements | Record the agreement as a concise behavioral contract for human approval. |
| `wyrd-plan` | Approved spec and finalized design | Define observable scenarios. Prepare executable tests for changes to existing behavior. |
| `wyrd-task-review` (acceptance) | Task and any required baseline tests | Independently check readiness, scenario coverage and applicable baseline proof before production edits. |
| `wyrd-implement` | Accepted scope | Write tests alongside new capabilities, satisfy accepted regression tests and record results. |
| `wyrd-task-review` (candidate) | Completed task candidate | Verify behavior and test integrity, then issue a verdict and any remediation. |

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
The maintainer initiates task and change reviews; implementation returns its
result to the caller without launching a reviewer or an acceptance checker.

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
4. ready implementation and remediation tasks derived from that revision;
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

Resolve a decision when plausible implementations differ in correctness,
resource guarantees, failure behavior, concurrency, ownership, supported
behavior or required proof, even inside a private module. Ordinary reversible
implementation decisions remain implementation-owned. Resolve repository
contradictions only when they prevent specifying or delivering this change
correctly; report unrelated documentation drift separately.

Stop elaborating when the agreed outcome, affected owner, material constraints
and credible verification are clear. Do not fill categories, templates or
scenario lists with additional scope.

### Ambiguous wording

Consult the approved spec, design notes and owning authority first. Resolve
reversible private coding choices autonomously. When those documents support
one reading (the narrowest owner, the design note and the stated outcome agree),
take it, record it as an interpretation in the task evidence, and continue. Only
when no reading fits them and the choice changes observable behavior, required
coverage, or a material boundary, report the exact wording, competing
interpretations, the smallest decision needed and a recommendation to the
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
6. For each proposed task, can you reconstruct the implementation flow from
   the packet? Identify any material decision you would have to guess and
   the competing outcomes. Apply [implementation readiness](#implementation-readiness).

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

A `$wyrd-design` conversation normally starts the packet at
`changes/active/<slug>/design/notes.md`, with supplemental files only as needed.
It records the problem, agreed solution, end-to-end implementation flow,
evidence, material decisions and observable success before a spec exists.
Design status is `exploring` or `finalized`. Finalize when the user agrees the
proposal and no unresolved decision would materially change the solution.
Stopping a conversation with such a decision open leaves it `exploring`;
private coding choices need not be settled. Finalization makes the design ready
for specification, not approved for implementation. Design may propose changes
to repository standards, recording the exact conflict and the user's decision
without silently changing authority. Required authority updates must be
resolved before spec approval.

`wyrd-spec` consumes the finalized notes and relevant supplements to record the
agreement without redesigning it. `wyrd-plan` reads both the approved spec and
the design to decompose the selected approach into tasks. Distinguish explicit
decisions from illustrative sketches and private suggestions. Revalidate claims
only where they matter to the current handoff; missing material decisions
return to design. The approved spec remains the behavioral contract.

Use one tracked, repository-local change packet while work is active. Keep the
packet with the implementation so ordinary branches, worktrees, pull requests,
and task branches all see the same approved authority without ignored files,
forced staging, or cross-branch retrieval.

The normal branch shape is:

```text
<base branch>
  `-- change/<slug>                 approved spec, tasks, integrated code
       |-- task/<slug>/TASK-001     one task branch
       |-- task/<slug>/TASK-002     another task branch
       `-- task/<slug>/TASK-001-R1  remediation branch when needed
```

Store the active packet under:

```text
changes/active/<slug>/
|-- design/                    agreed solution, flow and supporting evidence
|   `-- notes.md
|-- spec.md
|-- tasks/
|   `-- TASK-001-<name>.md
`-- review/<review-name>/
    |-- verdict.md
    `-- TASK-001-R1-<name>.md
```

The directory is tracked normally. Git staging and commits still require the
caller's authorization; no workflow step uses force-staging. After explicit
spec approval, record the approved revision before task branches fork. Each
task branch starts from the change branch and merges back into it. Dependent or
remediation branches start from the updated change branch. Branch names,
worktrees, scheduling, and merge mechanics remain caller-owned execution
choices rather than Wyrd lifecycle metadata.

Keep the complete packet present through final immutable change review. This
lets reviewers read the approved spec, tasks, and task evidence directly from
the reviewed candidate. If review requires remediation, append remediation
tasks to the same active packet and review the new immutable target.

A `PASS` verdict from `$wyrd-change-review` automatically invokes
`$wyrd-complete` in the same workflow turn. Completion condenses durable context
to one tracked record and removes the active packet:

```text
changes/completed/<year>/<slug>.md
```

The completion record preserves intent, shipped behavior, lasting invariants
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

The completed record and active-packet deletion are ordinary reviewed changes
and do not depend on squash merging. Merge-commit and rebase workflows retain
the deleted Markdown blobs in Git history; squash workflows may not. Optimize
for a clean current tree and use the repository's chosen merge policy rather
than rewriting history to remove small text artifacts.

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
For each runtime promise, identify the production entry point, positive
evidence of execution, applicable bounds or ordering, and a plausible failure
the evidence must detect. Include an executable observation for each runtime
invariant. The approved spec or governing authority fixes the limits. Reference
obligation IDs without duplicating promises.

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
`wyrd-task-review` packages validated review findings into remediation tasks
under that same spec. Default to one task; split only for real dependencies,
distinct behavioral owners or independently deliverable outcomes. Include each
outcome's necessary consumer and test updates rather than creating mechanical
subtasks.

### Implementation readiness

Write each task so a small model at high reasoning effort can implement it
from the task, its explicit references and the named repository patterns.
The implementer may inspect source to follow those patterns. The task must
settle every material decision needed to connect them.

Trace one real input through the owner to its consumer. Where relevant,
identify the entry points and types, data representation, state lifetime,
ordering, concurrency, admission before allocation, cancellation, error
propagation, cleanup and recovery. State what is reused or replaced and
which observation distinguishes correct behavior. Reference a settled
decision at its source instead of duplicating it.

Try two plausible implementations. If both fit the instructions but differ
in correctness, resource guarantees, security, ownership, failure behavior
or required proof, the task is incomplete. Resolve the difference from
authority or the agreed design. Return an unsettled design choice to design
and a material contract change to specification. Leave equivalent private
choices such as helper names and loop structure to the implementer.

Apply this check to each scope proposed for release, including remediation.
Identify the missing predecessor output for deferred work. A test can
establish an observable result while leaving its implementation ambiguous.
Check both in the same acceptance review. Completed work retains its verdict.

### Task contents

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
parent_task:
remediates: []
---
```

- task ID, kind (`implementation` or `remediation`), and status;
- approved spec ID and revision;
- mapped requirement, invariant, and acceptance IDs;
- outcome, scope, existing owner and missing behavior;
- the agreed approach and relevant design references;
- inputs and their actual sources, outputs and their consumers;
- an ordered list of user-journey scenarios mapped once to approved obligations;
- credible verification at the required test tier, with the test owner and
  runner, exact selectors and commands for all named tests;
- applicable owner lanes, boundary and format/lint checks;
- relevant exclusions and any real dependencies or material blockers; and
- for remediation, the parent task and validated finding IDs.

Each task implements an agreed part of the flow: input and source → agreed
change → output and consumer → observable proof. Inputs come from existing
repository behavior or an identified predecessor task's output. Explain which
output a dependency supplies; do not add placeholder tasks for existing
capabilities or fabricate inputs to hide a missing connection.

Use the smallest readable structure and enough of the agreed approach to
execute without rediscovering the solution. Group the task's changes into
user-journey scenarios: one actor's goal followed from real input through the
delivered flow to the result that actor observes, covering every agreed change
the journey crosses. Write one scenario per distinct user outcome; a change
with no user outcome of its own belongs to the journey it serves. Each
scenario references its approved requirements or governing authority and
states:

- the actor, starting state, and real input, with its source;
- the trigger;
- the expected result, and required absence of side effects;
- its cases: required variants and negative, tenancy, concurrency, restart and
  lifecycle cases, which stay inside the journey rather than becoming scenarios;
- the real consumer path or delivered artifact, test owner, tier and runner
  where applicable, and assertions that distinguish correct behavior from
  an incomplete change;
- any focused owner test that protects distinct behavior at a cheaper tier; and
- for a journey that changes existing behavior, the missing behavior that
  should make the journey fail before production changes.

Include these details only as needed to make the scenario unambiguous. A
scenario is a user journey, not a separate task, a single unit test, or a new
requirement. Benchmarks, measurements and closeout runs are verification
steps, not scenarios. Name the production paths and symbols, material signatures, state and error
boundaries, ordering, replacements and preserved tests. Leave equivalent
private choices to implementation. Static or already-correct behavior needs
appropriate proof, not manufactured tests.

Maintain one acceptance list through planning and implementation. Implementers
add proof references and results to its existing entries, preserving required
cases without repeating the contract in an obligations ledger or a second
evidence table. Older packets may use their existing proof rows or bullets
without a rewrite. Record shared proof and commands once and reference them
from the entries they cover.

The scenario's expected behavior, required observation boundary, and assertions
remain fixed while evidence is added. Record the actual assertion or observation
location, focused command, RED and GREEN results where required, the tested
revision, and material limitations. Preserve the [accepted scope](#acceptance-integrity) as tests are added.
Leave a required case open and record the blocker when its proof cannot be run.
Route missing scenarios to the acceptance author with the existing
requirement reference. Keep the original promise and ID.

Proof exercises actual inputs and demonstrates the promised outputs. At
connected boundaries it establishes that the downstream consumer uses the
predecessor's output through the agreed path. Preserve the end-to-end
acceptance journey; disconnected fixtures alone do not prove the delivered flow.

A task becomes ready when its obligations are covered, material decisions
are settled and its runtime scenarios have `ACCEPTANCE_READY`. For dependent
work, use the actual predecessor output to review the scenario and any
required baseline tests before starting that scope. Artifact-only tasks proceed with named inspections.
No task may weaken, reinterpret or enlarge the approved spec. Preserve required
journeys and shipped language surfaces; full journey lanes and required broad
aggregates run on the integrated candidate at change review.

Task status moves through `proposed`, `ready`, `in_progress`, `review`, and
`complete`; use `superseded` when an approved spec revision or replacement task
invalidates it. Reviews keep the candidate source, requirements, and scenario
expectations immutable; reviewers may write reports and remediation tasks in
the review directory. The caller or active execution harness records the
task-review verdict in the active packet or delivery system when needed.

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

Planning names the test owner, tier, runner and required setup. Once a test
exists, its author records the location, assertions, exact selector and focused
command under [named tests](../TESTING.md#named-tests). Related tests may share
a selection. Verify every expected case ran.

## Executable acceptance

Classify each runtime scenario against the starting revision. Can a caller
exercise the behavior being changed through a real entry point today?

| Scenario | Planning and independent acceptance review | Implementation and candidate review |
|---|---|---|
| New capability with no executable path | Review real input sources, trigger, consumer, expected results, failure cases, prohibited effects and how to observe them. | The implementer writes and runs tests alongside the capability. Review the actual assertions and results against the accepted scenario. TDD is `NOT_APPLICABLE`. |
| Change to executable behavior | The planner reuses or writes focused tests and runs them on the baseline. Review the tests and the expected behavioral failure before production edits. | The implementer makes the accepted tests pass. Review RED, GREEN and test integrity. |
| Preserved or already correct behavior | Identify adequate existing proof or fill a coverage gap against the baseline. | Verify preservation. Do not manufacture a failure. |

A new operation joining two existing components can have no executable path
even when each component has tests. A bug fix or changed result through an
existing operation still needs a regression test, even if it uses a new
module. A missing fixture, broken environment or missing predecessor does
not make an existing path new. In mixed work apply the rule to each case
within its journey. Preserve the tests for existing behavior.

For a new capability the reviewed scenario is the acceptance contract.
Describe what a plausible faulty implementation would get wrong and how the
test would expose it. Do not write speculative tests, build stand-ins, invent
selectors or run predecessor suites to obtain a planning verdict. No RED
or GREEN cycle is required. The implementer records executable evidence
before candidate review. Both paths require the same final test coverage.

Apply this distinction to remaining work in existing packets. Keep valid
prior tests, verdicts and recorded history. Resolve conflicting task mechanics
through the planner. For work completed under an earlier workflow, audit
actual tests and controls at candidate review. Never reconstruct historical
RED or backdate review.

### Executable proof

When writing tests, exercise each promise through the real planner, ingress, worker or
lifecycle and required dependencies on each shipped surface. Follow actual
inputs to the consumer. Focused owner tests can cover distinct invariants.
Use deterministic counts, ordered events, synchronized interleavings, typed
errors or observed release where they establish the guarantee. Establish
positive execution independently of a zero or upper bound. Trace measurements
to actual producers over the same operation and window. Reject absent or
invalid samples, skipped cases, incomplete runs and unmatched comparisons.

Demonstrate that each distinct measurement mechanism and material bypass risk
detects a known failure. Reuse a diagnostic RED when sufficient. Otherwise use
a controlled input or an isolated negative control without altering the
reviewed source. Share controls across equivalent cases. For example:

| Shortcut | What exposes it |
|---|---|
| Helper passes while the planner bypasses it | Send real input through the planner and observe the selected execution and result. |
| Missing metrics read as zero | Observe a known nonzero operation, then require rejection of an absent sample. |
| Allocation precedes admission | Drive a real refusal, observe the admission attempt and assert no allocation before rejection with a working allocation probe. |
| Two callers charge one event | Exercise both paths for the same operation and assert one attributable charge, then a distinct operation adds its own. |

## Acceptance integrity

Pin the starting source, task and spec revision. For changes to existing
behavior also pin the baseline tests and any test-only changes. Use commit refs
or HEAD plus tracked diff and untracked content checksums. For a dirty base,
preserve the relevant starting contents before editing so reviewers can
isolate the test delta from existing work. A checksum alone cannot show what
changed. Keep snapshots outside review reports. Do not stage or commit
without authorization.

Independent acceptance covers the required cases, expected results,
thresholds and observation boundaries. Changes to those require renewed
review. For a new capability the implementer may write and refine tests
within that agreement. Candidate review checks their fidelity.

For tests reviewed before implementation, preserve retrievable source or
hashes of the reviewed blocks, including fixtures and controls. Changes to
accepted test code, selectors, adapters or measurement sources return to the
acceptance author for independent review before use. Additional tests may
supplement accepted proof. Product changes require spec approval.

Reuse evidence only while relevant inputs remain equivalent. Changes to code
under test, dependencies, configuration, data, harness or commands invalidate
affected results. Rerun them on the final candidate. Ordinary production edits
require fresh execution, not renewed test review unless they change the proof
itself. Reuse a reviewed shared harness while its inputs and use remain valid.

## TDD execution

Use the [scenario distinction](#executable-acceptance) for packet work,
remediation and bounded direct instructions. Direct work needs no packet
verdict. For packet work the author of baseline regression tests must be
independent of the implementer.

1. **Baseline.** Only for changes to existing behavior, run the focused
   test before production edits. Record RED from the expected behavioral
   failure. Compilation or setup failures and empty selections never count.
   Explain unexpected passes and verify already-correct behavior.
2. **Review.** For packet work obtain independent `ACCEPTANCE_READY` for
   the scenarios and any required baseline evidence before production edits.
3. **Implement and verify.** Work one accepted journey at a time. For a new
   capability write tests with the implementation. For changed behavior
   record GREEN against the accepted tests. Confirm each case ran and passed,
   demonstrate applicable failure controls and refactor as needed. Before
   advancing rerun affected earlier journeys and deterministic invariants.
   Inspect ownership, obsolete paths, isolation, complexity and local rules.
4. **Compare before advancing each journey** only for benchmarks explicitly
   requested for this change. Use the authorized small comparison against a
   frozen baseline with matching inputs and configuration before expensive runs. Judge correctness, latency
   and resource cost independently against applicable approved criteria.
   Inconclusive or smoke-only results cannot establish a performance bound.
5. **Verify** the final affected checks and record results against the task
   entries. Leave full journey suites and broad aggregates to change review.

Report behavioral verification, TDD compliance (`PASS`, `VIOLATED`, or
`NOT_APPLICABLE`) and acceptance review history separately. Missing required
RED violates TDD. Missing required review is a separate process violation, even
when RED ran on time. Stop affected work and return missing review to the
caller. Have an independent reviewer audit the scenarios and any required
baseline proof. Verify delivered tests and failure controls at candidate review.
If the original baseline is unavailable, assess current proof and disclose
the limitation.
Resume only after `ACCEPTANCE_READY` for the affected scope. Preserve both
violations where applicable. Never undo correct work, manufacture historical
RED or backdate approval.

## Review and remediation

The maintainer initiates review, directly or through an explicit instruction to
an orchestrator. Implementers and reviewers return results to the caller;
neither automatically launches the next implementation or review phase.

Acceptance mode reviews the pinned task and any required baseline tests.
Only `ACCEPTANCE_READY` releases the covered runtime scope of a packet task. Return
`ACCEPTANCE_FIX_REQUIRED` to the planner for an incomplete implementation
handoff or inadequate proof,
`SPEC_REVISION_REQUIRED` for a material contract decision or `BLOCKED` for
missing access, subject or independent review. The document comprehension
pass cannot grant readiness.

Candidate mode inspects one immutable cumulative task candidate against the
approved spec, original task, all remediation tasks, and available evidence. It
returns `PASS`, `FIX_REQUIRED`, `SPEC_REVISION_REQUIRED`, or `BLOCKED`.
Check assigned spec requirements independently of the task's scenario list,
then check scenario coverage, implementation correctness, and evidence strength
separately. Compare the actual assertions and exercised boundary with the planned
case before accepting its result. Passing planned tests cannot excuse an omitted
requirement.
Keep one primary reviewer and an independent coverage/finding validator for
the first review, with specialists for affected boundaries. Focus remediation
review on closure and affected paths; preserve independent validation of any
new finding. See `wyrd-task-review` for delegation and report details.
The first review covers the complete base-to-candidate range. Post-remediation
review checks finding closure, the latest fix diff, and affected paths against
the original task, retaining the cumulative candidate as context. Carry forward
source-backed evidence for unchanged behavior unless changed dependencies,
authority, or new evidence invalidate it; record why any area is reopened.

A blocking finding requires an explicit requirement, governing authority, or
supported-use regression, a concrete scenario, and a material consequence, or
an explicit mandatory repository-gate violation. Distinguish a source-proven
implementation defect from an evidence gap: missing proof does not establish
that the code is wrong, but required behavior without credible proof cannot
pass. A contract ambiguity requires clarification, not the reviewer's chosen
semantics. Reachability alone is insufficient.
Corrections must justify their implementation and maintenance burden against
deletion, reuse, and smaller alternatives without weakening required safety
boundaries. After two unsuccessful remediation reviews, assess convergence
and set the next bounded scope; do not restart the full audit automatically
or grant an automatic PASS.

Every actionable finding has a stable ID, exact location, mapped requirement
or authority, starting conditions and trigger, expected behavior, actual
behavior or missing proof, concrete consequence, and supporting evidence.
A review matrix records the verdict against existing requirement and scenario
references; it is not another requirements ledger. Behavioral claims require
appropriate executable evidence; source inspection may establish structural
constraints. A finding is not new product authority.

`wyrd-task-review` packages validated `FIX_REQUIRED` findings into the minimum
cohesive remediation task. Classify against the reviewed candidate. A defect
in an executable path needs regression proof even if the original task was
new. Reuse valid tests. After the verdict, prepare missing regression tests
on a separate candidate or return their specification to the planner. For
a still absent capability, review the corrected scenario and let the
implementer write tests with the change. Obtain fresh independent acceptance
for changed scope or proof. Keep the review subject immutable.
An implementation defect needs a correction at its owner; an evidence gap may
need only a test or valid execution evidence. If the required outcome changes
approved behavior or a material constraint, or that behavior is ambiguous,
return `SPEC_REVISION_REQUIRED` instead. Never prescribe production churn or
historical RED evidence to repair a TDD execution-order violation.

## Final change verification

After all tasks are approved and integrated, final review maps every required
specification obligation to the strongest applicable evidence, checks
cross-task seams and required user journeys, and inspects the complete immutable
base-to-target range. It returns `PASS`, `FIX_REQUIRED`,
`SPEC_REVISION_REQUIRED`, or `BLOCKED`.

The review phase never edits its subject. `PASS` immediately hands its
validated completion payload to `$wyrd-complete`, which writes the compact
record and removes the active packet. Completion does not merge, push, deploy,
or grant product authorization.

## Primary grounding

These sources inform the workflow but do not override Wyrd authority:

- [Rust RFC template](https://github.com/rust-lang/rfcs/blob/main/0000-template.md)
  — summary, motivation and guide-level examples before reference-level detail;
- [Kubernetes KEP template](https://github.com/kubernetes/enhancements/blob/master/keps/NNNN-kep-template/README.md)
  — reader-facing proposal and goals, separate design details, test plan and
  production-readiness questions;
- [GitHub Spec Kit specification template](https://github.com/github/spec-kit/blob/main/templates/spec-template.md)
  — plain-language scenarios, independently testable outcomes and measurable
  success criteria; Wyrd applies TDD where required and retains its journey rules;
- [Kent Beck, Canon TDD](https://newsletter.kentbeck.com/p/canon-tdd) — one
  scenario at a time, with Red-Green-Refactor for changed behavior;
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
