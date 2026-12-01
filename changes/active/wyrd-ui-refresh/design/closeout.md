# Wyrd UI refresh closeout

Status: approved closeout sequence retained. CLOSE-001 is under remediation/
review; [its execution state](../closeout-001-state.md) owns progress.
[CLOSE-002 design](closeout-002/README.md) is finalized by maintainer approval
on 2026-12-01.
No production change or new runtime proof is created here.

## Problem and outcome

Repeated reviews packed simple page reads into complicated SQL and introduced
unapproved machinery. The closeout implements the agreed page contracts and
necessary shared foundations with bounded reads, existing owners and focused
verification. An implementor must not redesign settled behavior from old drafts.

## Governing purpose

CLOSE-001 through CLOSE-003 are the final reconciliation of the original
TASK-001 through TASK-010 and their remediation work into one coherent change.
They are not a second feature programme or permission to rebuild those tasks.
Start from their integrated code, approved outcomes, existing tests and selected
unintegrated branch work. Retain correct behavior, apply the agreed SQL and
ownership simplifications, remove superseded machinery, and finish the actual
integration gaps identified by the closeout design. Historical PASS records are
evidence, not a substitute for checking the reconciled result.

Each closeout task owns its assigned portion of that reconciliation. Together
the three tasks must account for the previous work; CLOSE-003 supplies the final
cross-task verification. Do not make CLOSE-001 redo every earlier task or add
unrelated improvements. The explicitly approved policy/accounting extensions
remain within that reconciliation's agreed scope.

## Three sequential tasks — approved

1. CLOSE-001: shared server/storage/contracts, OSS tenant policy/accounting
   foundations and selective PR-REVIEWS/Oracle integration.
2. CLOSE-002: Observe and Verify page implementations using their approved SQL.
3. CLOSE-003: Cards, Home and settings, then integrated verification.

The closeout-001-sql folder is the agreed per-page SQL source. Its name does not
move every page implementation into CLOSE-001. Experiment page work is deferred
to verdict-response-mapping. No fourth task or eleven-step replacement sequence.

## Current closeout standards

- **A1 — SQL simplicity.** One readable query per panel is preferred over a
  packed result. No GROUPING SETS, tagged result shapes or shape flags for built-in
  page composition. Joins, CTEs and windows earn their place through an approved
  behavior. Do not optimize for the fewest statements. User-authored Query SQL
  retains the engine's ordinary SQL capabilities.
- **A2 — Read ceilings.** Record HTTP requests, SQL/Bifrost statements and
  sequential waves, including control/authorization costs. Counts do not grow per
  row. Reuse two-size StatementCapture. PostgreSQL evidence demonstrates the
  intended index path; Bifrost evidence demonstrates relevant partition/file
  pruning. Bifrost sorts are allowed. Mandatory verification is not waived.
- **A3 — Shared ownership.** Do not compensate for storage guarantees in UI SQL.
  Keep the already-approved removal of UI span deduplication; do not resurrect
  that decision through another experiment or repeated review finding.
- **A4 — Bounded reviews.** Reviews are maintainer-initiated and check the assigned
  contract, plain queries, actual user behavior and applicable budgets. Existing
  two-FIX_REQUIRED escalation for this change remains; it is not an automatic
  review loop or a shared hook/skill rewrite. Missing required proof remains work
  to finish. Settled findings require new relevant evidence before reopening.
- **A5 — Explicit page contracts.** Later page tasks reference each page's views,
  approved SQL, pagination, permissions, loading behavior, read ceilings and code
  to replace. Mark old packet read tables superseded rather than rewriting their
  history into new requirements. Do not design new SQL in the task packet.
- **A6 — No scope invention.** New tables, migrations, engine behavior, public
  contracts/filter fields or harnesses beyond approved scope require a maintainer
  decision. Already-approved foundations do not require approval again. Reuse
  existing journeys, fixtures and owners; no benchmark or synthetic host load.

Apply the approved repository/implementation-plan wording changes within the
closeout scope. Do not weaken invariants/tests or change shared skills/hooks.
For CLOSE-001, verify server/storage/writer/Oracle behavior at its owner; page
mock and composition checks belong to the tasks that actually change those pages.

## Locked boundaries

- The verification engine is independent. PRs are one queued-admission trigger.
  PR metadata belongs to the GitHub owner and never gates verifier progress.
- Selectively integrate the existing PR-REVIEWS branch according to
  [the approved disposition](closeout-001-disposition.md), adapting the existing
  writer to [the approved flat schema](closeout-001-schema.md). Do not rebuild it,
  merge the whole branch blindly or import dirty FIND-8 recovery/ACK work.
- Use existing authorized Bifrost reads and execution readers; no new generic
  verifier endpoint or lifecycle authority for PR display.
- OSS owns generic versioned usage, pricing/rating, optional budgets, retention,
  activation and enforcement. Enterprise supplies commercial terms and billing.
- Metrics use plain DataFusion SQL. No PromQL evaluator, custom metric functions
  or browser-side rate/quantile calculations are introduced.
- Per-page SQL and later approvals replace old Q1–Q7 questions, mock assumptions
  and review drafts. [Current notes](notes.md) link each current owner.

## Work still required

CLOSE-001 completes its existing implementation/remediation and maintainer-led
review. CLOSE-002's finalized amendments are recorded in spec revision 7 and
[its proposed task](../tasks/CLOSE-002-observe-verify-reconciliation.md). Native
SQL/EXPLAIN, journey and read-budget verification remains execution work.
CLOSE-003 retains Cards/Home/settings and final integrated verification.
Existing RUM proof has only its documented limited coverage.
