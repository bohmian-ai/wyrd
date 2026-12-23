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
ask where a smaller safe PR, existing proof or narrower lane would suffice.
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
| Task | What is the smallest useful slice that can safely merge into `main` in one PR? | Restore locked tool installation |

Group work by the outcome and the evidence that establishes it. Split
packets when outcomes need separate approval and acceptance. Different
owners, dependencies, branches or PRs alone are reasons to consider separate
tasks within the same packet. A change may take one task when that task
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
the whole packet by default. Named tasks limit the scope. Resume from the
first unfinished step for each task, respecting dependencies, explicit stops
and action permissions. A task merge advances the plan. Only the complete
change goes to integrated acceptance.

The coordinator assigns one writer per slice and independent reviewers.
Retain the writer for ordinary fixes. Workers return without delegating.
Status requests are read-only.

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
4. **Merge the reviewed result.** Require independent PASS, repository
   approvals and green checks on the final PR revision. The temporary
   [CI recovery policy](initiatives/test-gate-runtime/design.md#temporary-ci-recovery-policy)
   governs only its named exceptions. Compare the proposed merge with the
   reviewed patch and current `main`. If the source or its assumptions
   changed, repeat affected checks and independent review of the delta
   and its consumers. Reuse unaffected evidence. An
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

### Completion

On final change PASS the caller immediately invokes
[`$wyrd-complete`](../.agents/skills/wyrd-complete/SKILL.md).
Retire only the accepted packet. Keep one historical record under
`changes/completed/<year>/<slug>.md` with intent, approved revisions, decisions,
rationale, lasting constraints, acceptance evidence, delivery references
and links to the current authorities. Omit exploratory proposals and process
history. Update initiative references to the completed record so no live
link depends on a deleted file. Record pending merges honestly.

For combined review, record the pending merge, reviewed commit and combined
PASS round together before retiring the packet. The review entry in that
commit may still show the previous round. Include reviewed closure edits
in the slice PR.
For an already merged change use a small documentation PR from the reviewed
trunk revision when authorized. Check record-only edits without repeating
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

`wyrd-plan` maps the entire approved revision to one dependency-ordered
plan in the existing packet. Give each task a safe merge boundary and
identify which promises require evidence across several merged tasks.
Split tasks when one outcome can be implemented, tested and merged safely
before another, even within one owner or release. Keep the contracts,
callers and proof needed to make each slice work. Put a first working path
before dependent rollout.

Estimate the handwritten change against a target of 300–800 lines. Smaller
tasks are fine. For a larger estimate, split the work unless a smaller
working slice would leave an invalid intermediate state. In that case,
explain in the task which invariant would break and what must land together.
For example, a writer and its reader may need to change together to keep
persisted data readable. That coupling does not extend to every feature
using those records. Never split mechanically by layer, file or line count.
Return changes in agreed release scope to design.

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

Follow the [authorized sequence](#delivery-sequence). The caller coordinates
phases and receives the verdict. Implementation cannot provide its own review.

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

Review the frozen candidate against its obligations, applicable authority,
actual callers and proof. The caller assigns an independent discovery
reviewer and a separate validator to check both coverage and
findings, even when discovery reports none. Give each the pinned contract,
candidate and evidence without an intended verdict. Assigned reviewers
stay read-only and do not delegate. For repairs use one fresh independent
validator for closure.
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

Group confirmed findings by cause in the current review entry. Keep stable
finding IDs, locations, affected consumers and the smallest observable
closure condition. That entry is the repair assignment. For integrated
findings link the affected tasks and preserve the round in the integrated
entry. Record execution evidence on the original tasks.

| Verdict | Decision |
|---|---|
| `PASS` | All assigned obligations have credible evidence and no confirmed blockers remain. |
| `FIX_REQUIRED` | Correct a confirmed defect or supply missing proof within the approved scope and repair limit. |
| `SPEC_REVISION_REQUIRED` | Resolve a material contract ambiguity or boundary change with the maintainer. |
| `BLOCKED` | Name the missing authority, access, independent review, immutable subject, unresolved task conflict or exhausted repair limit. |

Separate `EVIDENCE_GAP` from implementation defects (`MISSING`, `INCORRECT`,
`DRIFT`, `VIOLATION`, `REGRESSION`). If valid execution alone is missing,
request that run. Before requiring a new test, identify the specific failure
or required boundary existing coverage misses.

### Record the verdict before handoff

The caller owns the verdict record. In a standalone invocation the invoking
agent is the caller. For bounded direct work without a packet, return the
verdict and history in the existing handoff.

For candidate review, update the same task or integrated entry in `review.md`
before returning, delegating a repair or changing sessions. Include the
reviewed revision, verdict, round, open findings and decision needed to
resume. Keep one history across task and integrated handoffs. Stop and
report any recording failure. Final PASS goes directly to completion
without editing the reviewed packet.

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
authorizes completion. Without a committed candidate, use local task review
and defer final acceptance.

If changed source or a confirmed CI defect invalidates combined PASS before
merge, read the pending completion record even if the PR head is unchanged.
Match its reviewed commit and PASS round to the candidate and reconcile any
newer local decisions. Stop if the history cannot be established. Restore
the active packet locally from that commit and reopen the integrated entry
with its findings and the reconciled round. An older verdict in the restored
packet cannot lower the count. Record the outcome under the
[repair limit](#record-the-verdict-before-handoff) before withdrawing only
the matching completion edits. An invalidated round 2 PASS requires `BLOCKED`
before any further assignment. Repeat affected review and completion before
publishing a corrected candidate.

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
Apply the same [review rules](#review-and-remediation) across task and
integrated review. Count each reviewed repair once. Reviewers return their
assessment without editing the subject. The caller records non-passing
outcomes or proceeds to [completion](#completion) on final PASS.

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
