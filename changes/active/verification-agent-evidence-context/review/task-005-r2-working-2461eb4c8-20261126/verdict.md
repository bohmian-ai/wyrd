# TASK-005-R2 — FIX_REQUIRED

FIND-TASK-005-6 and FIND-TASK-005-7 close. FIND-TASK-005-2 remains only for
memory occupied by returned image/table citation IDs. The earlier source,
returned-content lifetime and PDF admission defects are corrected. No oversized
result delivery or tenant leak is alleged.

## Frozen worktree subject

The maintainer explicitly requested review of uncommitted work. This review
therefore identifies the candidate by file contents rather than inventing a
candidate commit or committing the work.

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/verdict-response-mapping`.
- HEAD/prior candidate: `2461eb4c8bd63fa960c3633ee1ce826a5a5cd581`.
- Original cumulative base: `512b8cbbab58d2043be9fb2c37a1506756d6d189`.
- Candidate source/authority fingerprint: **2,922 files**, SHA-256
  `60c579e6df0c5b59c2c95ee054a083b6facead217980ded9f3f7b6f401816edd`.
- Actual remediation diff: `git diff 2461eb4c8 -- crates sdks docs`, plus
  working TASK-005 evidence and untracked
  `fixtures/cards/artifact_workspaces/recorded-desk.yaml` and
  `recorded-desk-check.yaml`. Both fixtures were inspected.

The fingerprint covers Git-listed tracked and nonignored untracked files under
`crates/`, `sdks/`, `fixtures/`, `docs/`, `architecture/` and `agent_docs/`, plus
root AGENTS/Cargo manifests/lock/mise manifests/lock/TESTING, current task-review
skill, change workflow/execution guidance, packet spec, TASK-005 and the revised
R2 task. Sort and deduplicate paths; for each, hash UTF-8 relative path followed
by NUL, raw SHA-256 of file bytes, then NUL, into one SHA-256. Review reports
are excluded. The fingerprint was checked during review and before delivery.
This is an identity check, not a claim that unrelated dirty packet/workflow
changes were implemented by R2 or accepted by this task review.

Relevant owners are shared loader inspection, hosted selection/evidence/tools,
the inspection wire result, direct verification service, queued runner,
ResultPayloadBuilder, InputResolver, and their Python/hosted tests. No diffs,
patches or source archives are stored in this directory.

## Authority and independent assignments

Read [revised R2](../task-005-r1-2461eb4c8-20261126/TASK-005-R2-finish-resource-and-citation-custody.md),
[prior verdict](../task-005-r1-2461eb4c8-20261126/verdict.md), prior validation,
and the working original TASK-005's in-place R2 evidence. Behavioral authority
remains committed approved spec revision 9 REQ-013/015/016, original task label
revision 10, and the explicit maintainer decisions preserved in the prior
review. The newer dirty spec is not silently substituted. The 2026-11-26
approval expressly includes saving exact original mappings for both consumed
and engine-created attachment slots. Agent-only tools and accepted authority
through the deadline/next-run grant revocation remain settled.

Applicable root/nested contributor rules, current review/workflow/TESTING and
maintainer guides, Artifact inspection, hosted capacity, source custody,
authorization and recording authority also apply. Historical RED and new
benchmarks are not required.

| Reviewer | Scope and independent report |
| --- | --- |
| Fresh r2_ponytail_rev | Prior closure, changed consumers, proof strength, every specialist proposal and reconciled matrix: [validation](findings-validation.md). |
| r2_invariant_rev | Material retained-memory/session ownership changes, PDF admission and reference-byte/result bounds: [invariant report](task-review-invariants.md). |
| r2_domain_rev | Foreign-tenant hosted proof, image/table citation issuance, direct/queued saved mappings and historical readers: [domain report](task-review-domain.md). |

The two specialists cover materially changed resource and persisted-evidence
boundaries. No new deployment topology, coordination schema or broad owner
replacement called for another system/repo/maintainer reviewer. All selected
reports are present. The root orchestrated the independent work and recorded
its result; it did not validate its own findings. No new finding ID is retained.

## Coverage, closure and remaining correction

The [reconciled closure matrix](findings-validation.md#reconciled-closure-matrix)
is this verdict's coverage matrix. It connects existing requirements/scenarios
to implementation locations, actual assertions and recorded execution proof.
Original closed findings 1/3/4/5/8 and unaffected discovery/download/CI/source
authority proof are carried forward only where their dependencies remain valid.

FIND-6 now has a real second-tenant Agent refusing the first tenant's handle
without delivering cells or images. FIND-7 now issues visual/tabular references
and preserves exact consumed/attachment mappings through recorded details;
ordinary declared inputs and historical outputs remain supported. The wider
stored output is within the explicitly approved persistence correction.
PDF page and XLSX sheet citations use existing locator precision; this review
does not invent a page-coordinate transform or a new row locator contract.

One validated blocker remains, recorded once in
[findings-validation.md](findings-validation.md#retained-finding):

**FIND-TASK-005-2 — VIOLATION.** Image/table payload accounting is finalized and
retained before citation emission adds returned ID strings. The stored Citation
collection is charged separately, but that does not cover each ID copied into
the returned content. Text already reserves that room. The shared memory ledger
can therefore promise capacity still occupied by these IDs. Final result-byte
limits are independently enforced by ToolSession's capped serialization.

The bounded next task is
[TASK-005-R3](TASK-005-R3-charge-complete-citable-results.md). Correct the
complete-payload accounting/issuance handoff once at its existing owner; do not
reopen closed format, citation persistence or tenancy work.

## Convergence after two remediation rounds

R1 corrected local source lifetime and text citations but left output ownership,
visual/table citation issuance, persistence and one tenant proof incomplete.
R2 corrects those flows. The remaining FIND-2 case is incomplete accounting of
new fields appended during finalization, within the original retained-content
invariant. It is not a missed original format defect, a new scope demand or
an automatic round limit. Attachment persistence was a separately recorded
maintainer scope approval and is now satisfied. The next scope is one charge
handoff and focused proof, rather than another broad remediation pass.

## Execution and gate limits

Reviewers inspected source, actual assertions and the working task's recorded
results: 9 Artifact Python journeys, 5 details-reader journeys and 103 focused
Rust tests. Reported fmt/lints/Python format/lints/typecheck/codegen/tenant checks
and `git diff --check` passed. No reviewer reran runtime tests or benchmarks;
those counts are implementation evidence, not fresh review executions.
The root independently checked diff whitespace and candidate fingerprints.

The literal `docs:check` aggregate is **not green**: after generation its drift
step compares generated files to HEAD, and the legitimate regenerated
`llms-full.txt` is uncommitted. The implementation records byte-identical
regeneration and passing remaining docs stages. Generated-output parity and
commit-relative cleanliness are separate evidence. This report does not claim
the aggregate passed, change its check, or demand a commit to review the
explicitly requested worktree candidate. Recheck the normal gate on the eventual
committed candidate. No dependency change requires reopening dependency work.

Only review reports and a remediation task were written. No implementation,
fixture, generated output, commit, push or merge was changed by this review.
