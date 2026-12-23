# TASK-005-R1 — FIX_REQUIRED

Five prior findings close. FIND-TASK-005-2, FIND-TASK-005-6 and
FIND-TASK-005-7 remain; FIND-6 is an evidence gap, not a demonstrated tenant
leak. The remediation materially improves the implementation but does not yet
complete the approved Artifact inspection journey.

## Immutable subject and governing authority

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/verdict-response-mapping`.
- Original base: `512b8cbbab58d2043be9fb2c37a1506756d6d189`.
- Prior candidate: `b4e1ed3632c8190681773f67fa1d6f3e615e316b`.
- Candidate: `2461eb4c8bd63fa960c3633ee1ce826a5a5cd581`.
- Remediation diff: `git diff b4e1ed363 2461eb4c8`. This includes all seven
  commits, starting with `1c6ea93bf`; that first fix is not the exclusive base.
  The prior candidate is an ancestor, so no patch correspondence is needed.
- Original task: [TASK-005](../../tasks/TASK-005-artifact-inspection.md), read
  at the candidate. Prior verdict, validation and assigned correction:
  [original review](../task-005-b4e1ed363-20261125/verdict.md) and
  [TASK-005-R1](../task-005-b4e1ed363-20261125/TASK-005-R1-complete-artifact-inspection.md).

The committed approved spec is revision 9, covering REQ-007 and REQ-013–016;
TASK-005/R1 label their assignment revision 10. The unrelated working-tree spec
is newer. This review preserves the authority treatment of the original review,
including the explicit maintainer decisions: Agent-only artifact tools,
accepted authority through the run deadline, and grant revocation effective at
the next run. No finding requests standalone surfaces or mid-run grant refresh.

Other governing references are root/nested AGENTS, the current task-review skill
and change workflow, TESTING, maintainer/Rust/errors/agent-surfaces guides,
the approved Artifact tool design, and the owning Artifact inspection,
hosted capacity, security and verification-recording architecture sections.
No historical pre-fix failure run is required. An unanswered implementation
question supplies no approval; existing exact-source custody requirements
already govern the remaining citation seam. This verdict prescribes no new
persisted field or public contract.

## Independent review assignments

| Reviewer | Assigned scope and report |
| --- | --- |
| Fresh r1_ponytail_rev | Prior finding closure, changed callers/consumers, carried-forward proof, every specialist proposal and final coverage: [independent validation](findings-validation.md). |
| r1_invariant_rev | Material new PDF/TIFF decode dependencies and resource ownership; schema/GIF/cursor closure: [reader/resource review](task-review-invariants.md). |
| r1_domain_rev | Material external-source isolation and dynamic citation/custody, including recorded-result consumers: [domain review](task-review-domain.md). |

The fresh validator is the default remediation reviewer. Specialists were
added for genuinely changed resource/decoder and security/persistent-evidence
boundaries. No new deployment topology, coordination schema or broad owner
replacement warranted additional system/repo/maintainer reviewers. All selected
reports are present. The validator-origin image/table citation concern received
independent focused domain validation. The root orchestrated and recorded the
reconciled result; it did not review or validate its own findings.

## Coverage and disposition

The [reconciled closure matrix](findings-validation.md#reconciled-closure-matrix)
is this verdict's coverage matrix. It maps all eight prior findings to existing
requirements/scenarios, changed owners, actual assertions and recorded execution
evidence. Unaffected original passing evidence is carried forward for discovery,
verified transfer/no overwrite, mounted delivery, delayed-CI publication and
accepted-authority semantics.

Closed: FIND-TASK-005-1, -3, -4, -5 and -8. The advertised selections,
ignored GIF disposal, editable cursor ceiling, named PDF/TIFF pixel support,
and bounded retention/limitation proof have credible closure. Format support
does not waive the remaining memory invariant; actual compaction remains
TASK-007.

Retained findings are recorded once in
[findings-validation.md](findings-validation.md#retained-findings):

| Stable ID | Classification | Remaining gap |
| --- | --- | --- |
| FIND-TASK-005-2 | VIOLATION | Returned selection content outlives its memory charge; PDF cloning/parsing begins before admission. |
| FIND-TASK-005-6 | EVIDENCE_GAP | The expressly assigned foreign-tenant hosted handle refusal lacks execution/assertion proof. Positive and foreign-run isolation work; no leak is alleged. |
| FIND-TASK-005-7 | MISSING | Image/table selections issue no citation references; direct recording discards consumed-slot/original associations. Text citation acceptance is implemented. |

Validation rejected unsupported precision about a TIFF allocation multiplier
and did not rely on an uncertain external-map cancellation hypothesis. The
definite memory ownership and PDF admission defects suffice. The foreign-tenant
proof gap is one assigned consumer-boundary scenario, not a request for a
tenant-by-format test matrix.

Execute [TASK-005-R2](TASK-005-R2-finish-resource-and-citation-custody.md).
This is the first unsuccessful remediation review. The next scope completes
existing ownership/consumer flows and supplies one missing negative journey;
it does not reopen the five closed findings or expand product requirements.

## Post-review maintainer supplement

Maintainer decision, 2026-11-26: preserve each citation slot's association with
its exact file in recorded evidence for both dynamically consumed files and
engine-created attachment slots. The updated R2 task records this approved
scope supplement and persisted-readback proof. Attachment coverage is a human
scope decision, not a newly discovered finding or a change to this immutable
candidate's review result. The reviewed finding record remains historical.

## Verification limits

Reviewers inspected source, actual test assertions and candidate execution
records. Recorded results are 101 vala-verify, 55 hosted server, 70 loader,
22 Artifact integration tests and 21 Python artifact journeys, plus the listed
passing checks. These are implementation records, not fresh reviewer executions.
No reviewer reran tests or benchmarks. Relevant implementation/Cargo files match
the candidate; unrelated workflow/spec/TESTING/mise.lock changes remain intact.

The diff also carries Arrow/Parquet pin updates from TASK-004 alongside hayro
and tiff. This review records that dependency context and does not claim a new
full Arrow-fork audit or reopen unrelated TASK-004 work without a concrete
affected regression. The range passed `git diff --check`. Candidate identity
and relevant source immutability were checked before delivery. This review
changes reports/tasks only; no implementation, commit, push or merge occurs.
