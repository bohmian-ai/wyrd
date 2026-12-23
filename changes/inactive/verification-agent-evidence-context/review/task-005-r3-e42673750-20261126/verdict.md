# TASK-005-R3 — PASS

FIND-TASK-005-2 closes. All eight TASK-005 findings are now closed, including
the explicitly approved recorded-source mapping for consumed and attachment
slots. No remediation task is required.

## Immutable subject and authority

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/verdict-response-mapping`.
- Committed base: `2461eb4c8bd63fa960c3633ee1ce826a5a5cd581`.
- Candidate: `e4267375016073e74462c74babf1c6be0b6b669a`.
- Original cumulative base: `512b8cbbab58d2043be9fb2c37a1506756d6d189`.
- Actual review diff: `git diff 2461eb4c8 e42673750`, containing both R2 and
  R3 in one commit. Base is the candidate's parent; there was no rebase.
- Assigned correction: [TASK-005-R3](../task-005-r2-working-2461eb4c8-20261126/TASK-005-R3-charge-complete-citable-results.md).
- Prior verdict and validation: [R2 review](../task-005-r2-working-2461eb4c8-20261126/verdict.md).
- Original task and execution evidence:
  [TASK-005](../../tasks/TASK-005-artifact-inspection.md), read at the candidate.

The prior R2 candidate was an uncommitted snapshot on the same base, identified
by its 2,922-file fingerprint
`60c579e6df0c5b59c2c95ee054a083b6facead217980ded9f3f7b6f401816edd`.
It was not a Git object, and review did not save a source archive or patch.
Consequently this review does not claim an isolated Git diff from R2 to R3.
The fresh reviewer instead inspected the combined committed diff and rechecked
the carried R2 producer/consumer seams against their source-backed prior rows,
then checked the R3 charge/issuance correction and assertions directly.

Authority remains the committed approved spec revision 9 and original task
revision-10 assignment, with explicit maintainer decisions: artifact tools are
Agent-only; accepted run authority lasts through its deadline with grant
revocation effective at the next run; recorded evidence preserves original
mappings for both dynamically consumed files and engine-created attachments.
The last decision is a maintainer-approved supplement, not another discovered
defect. Unrelated newer worktree spec/workflow changes do not silently replace
that behavioral contract.

The reviewer also applied root/nested AGENTS, current task-review/workflow and
testing rules, maintainer/Rust/error/agent-surface guidance, and the relevant
Artifact inspection, hosted capacity, authorization and recording authority.

## Independent assignment and coverage

One fresh `r3_ponytail_rev` independently reviewed closure, the combined diff,
affected contracts/callers/consumers, actual assertions, carried evidence and
specialist applicability. Its report is
[findings-validation.md](findings-validation.md).

The default single-reviewer remediation path is appropriate: R3 changes the
already-reviewed shared citation/charge handoff and focused tests, without a
new owner, deployment topology, security boundary or persistence contract.
R2's resource and domain specialist evidence was reconciled against the
committed source. No missing specialist or new material finding required
another independent review. The root orchestrated the review, ran the focused
tests and recorded the independent verdict; it did not validate its own
findings.

The validation report's reconciled coverage matrix is the matrix of this
verdict. It preserves the seven prior closures and records closure of FIND-2
against REQ-016, the R3 correction and its proof. There are no retained blockers.

## Root-cause closure and convergence

The complete retained-content charge now crosses the common citation emission
boundary before the result is handed to `Delivered::keep`. Every image, table
and text reference grows that same charge before its ID is copied into the
returned payload. Text's old reference reserve only bounds result size and is
not also retained as memory, preventing double charging. Workspace accounting
for stored Citation objects remains separate.

If ID admission fails, reference emission is rejected, the rejected stored
Citation charge is returned and the reference collection does not insert that
ID. Busy returns before a ToolOutput reaches the model. Repeated reads retain
content, actual ID lengths and stored citations exactly once, and the session
drop releases their charges.

The earlier rounds corrected pieces of this ownership chain but left later
payload mutation outside accounting. R3 closes the identified shared handoff
for all content variants; this is the root correction specified by R3, rather
than another per-reader allowance. R2's tenant and saved-citation corrections
remain closed. No broader redesign, new scope or round-limit waiver was used.

## Behavioral verification and limits

Fresh review execution passed **3/3** focused library tests on the candidate
using the existing Postgres wrapper:

```bash
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'cargo nextest run --locked -p wyrd-server --lib -E "test(=verification::hosted::tools::pg_tests::citable_results_charge_their_returned_references) | test(=verification::hosted::tools::pg_tests::opened_content_stays_charged_until_the_session_drops) | test(=verification::hosted::inspection::tests::selections_charge_working_memory_and_returned_content)"'
```

Nextest run: `43c8ebc2-e5fb-4fc4-9e4a-78166322c803`; three selected tests passed,
722 were unselected, exit status 0. Postgres and mailpit were healthy. These
tests establish exact post-citation accounting for image/table/text twice each,
ID-specific refusal and rollback, session completion/abort release, and the
underlying selection lifetime.

The reviewer inspected the recorded two focused integration passes (hosted
Busy sends no image and citation locations) and the passing saved-citations
Python journey. Those were not rerun during review. The exact ID-admission
refusal is exercised at the real citation owner; the existing hosted Busy
negative and source propagation establish no model delivery. A synthetic full
Agent memory-pressure setup is not required to repeat that same refusal path.

The Python journey's initial Postgres connection failure prevented test start;
it is not behavioral RED. Its successful retry is recorded. Historical RED,
new benchmarks and broad journey suites are not acceptance requirements here.

Recorded R3 fmt/lints and full committed `docs:check` pass, including the
previously commit-relative generated-output drift check. R2's applicable
format/type/codegen/tenant and details-reader proof remains source-backed.
The root independently checked range whitespace and verified HEAD plus relevant
implementation, fixtures, docs, Cargo, architecture and TASK-005 remained the
candidate before delivery. Unrelated worktree edits and untracked review
records were preserved.

This is the TASK-005 completion gate, not final integrated change review or
merge approval. No implementation, commit, push, merge or deployment was
performed by this review, and the active change packet remains in place.
