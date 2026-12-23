# TASK-005-R2 independent validation

Recommended verdict: **FIX_REQUIRED**. FIND-TASK-005-6 and FIND-TASK-005-7
close. FIND-TASK-005-2 remains only for reference strings appended after the
returned-content charge is finalized. Its former reader-return lifetime and
PDF-before-admission defects are corrected. No new finding ID is introduced.

## Reviewed subject and authority

The user explicitly requests review of uncommitted R2 work on
`2461eb4c8bd63fa960c3633ee1ce826a5a5cd581`. The subject is the working diff
from that base, the working TASK-005 execution record, and the two untracked
`recorded-desk{,-check}.yaml` fixtures. It is not represented as a committed
candidate. Root freezes the relevant 2,922-file source/authority set under
SHA-256 `60c579e6df0c5b59c2c95ee054a083b6facead217980ded9f3f7b6f401816edd`
and rechecks it; a change to the reviewed subject blocks this attempt. The
review directory contains reports only, not source copies or patches.

Read the R2 task, prior verdict/validation, original task and working R2
execution evidence, actual diff and affected consumers, root/nested rules,
maintainer/Rust/error/agent-surface guidance, testing/workflow and relevant
Artifact inspection, hosted capacity and recording authority. CodeGraph
preceded targeted source tracing. The committed approved spec is revision 9;
the task assignment remains labelled revision 10. The unrelated newer working
spec is not substituted for the reviewed contract.

The maintainer's explicit decisions remain authoritative: Agent-only artifact
tools; accepted authority through the deadline with next-run grant revocation;
and persisted exact-file associations for both consumed and engine-created
attachment slots. The latter is recorded in the revised R2 task as a human
scope supplement, not a new independently discovered finding. Saving those
associations needs no repeat approval for the same behavior.

## Independent boundary reconciliation

Read and independently source-validated both selected reports:

- [Reader/resource review](task-review-invariants.md): selection and delivered
  content lifetimes, PDF admission, reference-byte accounting and result cap.
- [Domain review](task-review-domain.md): foreign-tenant hosted refusal,
  image/table references and locators, direct/queued recording, saved readback,
  historical outputs and shared source-format policy.

The fresh validator covers prior finding closure, assertions and execution
proof, specialist applicability and affected contracts/consumers. These are
material changed resource and persistent-evidence/security boundaries; no new
deployment topology or coordination owner warrants another specialist. Both
reports are present. No unvalidated new blocker is retained. The one retained
cause was independently found/traced by the resource reviewer and validator.

## Reconciled closure matrix

This is the R2 verdict's coverage matrix. Prior evidence for unaffected
discovery, verified transfer, no overwrite, delayed-CI publication, accepted
authority and the five already closed findings is carried forward.

| Finding / existing requirements and scenarios | Implementation and actual proof inspected | Result |
| --- | --- | --- |
| FIND-1, -3, -4, -5, -8; prior assignment | Schema, GIF disposal, cursor ceiling, PDF/TIFF visual capability and bounded retention/limitation evidence remain unchanged except necessary typed reference projection. Existing mixed-format/content assertions are retained. | PASS — prior closure carried forward. |
| FIND-2; REQ-016; scenarios 1/4/6 | Selected now carries ByteCharge and Invocation keeps it in attempt-owned Delivered; bounded remote images use the same owner. Selection tests retain charge until transfer/drop. Hosted owner test covers ordinary completion and aborted attempt. PDF reserves before dimensions clones/parses; cramped PDF-shaped bytes produce Busy before parse failure. Existing hosted capacity refusal still sends no image. Image/table IDs appended later are not charged. | FAIL — former lifetime/admission paths corrected; retained final-payload subcase below. |
| FIND-6; REQ-013, REQ-015–016; scenario 6 | Registered-server journey now creates tenant B's own principal, gateway, Mcp and Verifier; B's actual model attempts A's handle. Assertions check external_source, a nonempty B model-request set, no cell markers and no image_url. Positive same-attempt selection and later-run refusal remain. | PASS — CLOSED; the formerly missing foreign-tenant consumer proof is supplied. |
| FIND-7 reference issuance; REQ-015–016; scenarios 1/2 | Common cite() handles Image.reference, TableRow.reference and TextUnit.reference against Selected.located. Real saved-citation journey consumes actual plot crop pixels and ordered CSV cells; accepted citations carry region/line locators under distinct consumed slots. Expired/invented/unopened negatives remain. | PASS — text-only admission/issuance cause corrected. |
| FIND-7 saved identity plus approved attachment supplement; scenarios 2/5 | Direct writer partitions declared inputs from engine-added evidence; queued runner keeps added evidence for the same output builder. StoredOutput optionally serializes the added map; InputResolver merges it with declared evidence without replacing declared names. Saved-citation journey reloads details and resolves two consumed slots and an attachment slot to exact Artifact version/UID/path, preserving the declared judge input. | PASS — CLOSED for exact persisted source association, using existing asynchronous recording/read owners. |
| FIND-7 source format and historical/shared readers | Citation validation now obtains Artifact listed format through inventory, matching open's content-type/extension policy. This explains the Run-logged PNG raw-text failure at the shared owner. Optional evidence decoding preserves historical output behavior; writer tests and recorded details-reader journeys support affected consumers. | PASS — source producer/consumer agreement corrected; no new recording engine or SQL migration. |

## Retained finding

### FIND-TASK-005-2 — VIOLATION: returned image/table reference strings bypass retained-memory accounting

**Proposal disposition:** resource report's remaining FIND-2 is **CONFIRMED**.
This is incomplete closure of the original complete returned-content accounting
promise, not a newly imposed product requirement. Original premature release
and pre-admission PDF parsing are no longer asserted as defects.

**Authority:** REQ-016 applies existing byte/memory limits to inspection.
`architecture/wyrd-design.md` hosted capacity requires shared accounting for
retained bytes without promising occupied memory again. Revised R2 item 2
requires charges with returned content through the consumer's lifetime.

**Exact locations:** `hosted/inspection.rs:203` retains image base64 length;
`:308–314` retains table header/cell string lengths; `hosted/tools.rs:777–782`
transfers that charge to Delivered before cite(); `:832–840` then materializes
reference strings in the returned content. Text at
`hosted/inspection.rs:469–470,497` reserves REFERENCE_BYTES per unit.
`hosted/workspace.rs:1331–1347` charges the separate stored Citation, not the
emitted ID string.

**Starting conditions and trigger:** an ordinary exact native Artifact is
opened as an image or a bounded table, so cite() adds a model-visible reference
to the image or each row. A normal 200-row table of tiny cells makes the
reference payload large relative to the charged cell bytes. Repeated opens
retain these IDs in the model's conversation for the attempt.

**Expected:** reserve the bytes of newly emitted reference strings before
materialization, and keep them accounted with their returned values. If the
remaining shared budget cannot hold them, the operation must stop Busy without
delivering unadmitted content. Those bytes release with the same attempt owner.

**Actual and proof:** image/table selection shrinks its charge before IDs are
known or emitted. Invocation transfers that finalized charge, then cite()
executes `Some(id.to_owned())`; it does not grow the returned-content charge.
Every ordinary ArtifactsOpen gets a workspace, but Workspace::issue's separate
charge covers the Citation object and its slot/locator data only. The returned
ID string is another allocation. The stored Citation charge cannot be counted
again as coverage for that ID. Text already includes per-reference room; image
and table do not. The working TASK-005 R2 limitation acknowledges the omission.
Current selection-only accounting tests do not execute this later citation
step, so their positive ledger assertions cannot close the final-payload gap.

**Consequence:** bytes admitted before citation emission now have correct
lifetimes, but the amount admitted still excludes newly retained fields. The
shared ledger may promise capacity occupied by those image/table reference IDs.
This is an explicit memory boundary, not allocator/RSS speculation or a demand
to account an unspecified metadata multiplier.

**Root cause and smallest correction:** selection and citation postprocessing
finalize different portions of one returned payload, but only the first portion
updates Delivered accounting. Complete admission/accounting at the existing
shared selection/citation/Delivered owner so every emitted reference string is
reserved before copying, with one retained accounting path for image/table/text.
Reuse ByteLedger/ByteCharge, existing workspace citation accounting and Busy;
do not add a second ledger or an arbitrary larger envelope.

**Observable closure:** execute a citable hosted image/table read and hold its
returned content; ledger accounting must include actual emitted IDs in addition
to independently stored Citation objects. Exhaust capacity specifically at
reference emission and assert Busy/no content delivery. Keep completion/abort
release tests and the existing real hosted no-image-on-capacity-refusal proof.
Use focused owner tests for this postprocessing seam, with the existing hosted
integration boundary where no-delivery is observed; no full suite or benchmark.

**Rejected conflation:** the final ToolSession Capped serializer still checks
the full JSON/media payload before delivery and explicitly refuses oversized
results. Adding IDs can cause that refusal, but there is no established
oversized-delivery defect and this finding adds no pagination requirement.
The retained defect is the memory omitted before materialization/retention.

## Disclosed limits that do not create further findings

PDF crops issue a whole-page locator because rendered pixels are not PDF page
coordinates; XLSX rows issue their canonical sheet pointer because the current
locator vocabulary has no workbook-row locator. The tool result still carries
actual selection, sheet/source-row data and exact original. These are honest
existing locations, while tested PNG/CSV citations retain precise region/line
locations. The approved requirement does not mandate a new coordinate transform
or locator type; no precision extension is added through review.

Failure-specific release is not separately exercised, but ordinary completion
and abort exercise the same attempt-owned drop mechanism. No separate retained
failure owner was found; another duplicate outcome test is not made a blocker.

The wider stored output is the explicitly approved persistence correction,
implemented as optional evidence in the existing record. It is not an
unapproved contract choice. Historical outputs omit the key and decode through
the prior path. The shared queued writer/reader changes are traced and supported
by recorded existing focused tests; no new queued source feature is inferred.

## Execution and documentation limits

Reviewed actual assertions and the working task's in-place execution records:
nine Artifact Python journeys, five details-reader journeys and 103 focused
Rust tests, plus the reported format/lint/type/codegen/tenant checks. These are
implementation executions, not new reviewer runtime runs. I ran no Cargo or
Python test suite and made no source changes. Diff whitespace checking is clean.

`docs:check` is **not reported as passed**. Its script regenerates docs, then
compares generated files to Git HEAD; that commit-relative stage fails on the
user-requested uncommitted generated llms-full.txt. The task records a second
generation producing identical bytes and passing other documentation stages.
That supports generated-content parity separately from aggregate gate status.
This review neither demands an unauthorized commit nor changes/waives the gate;
recorded aggregate execution remains a delivery limitation, and a later
committed candidate must establish its normal gate result.

Root must recheck the frozen file-set fingerprint before verdict delivery.
The review itself adds reports only; unrelated working-tree edits are preserved.

## Convergence after two unsuccessful remediation rounds

R1 fixed source lifetime but left output lifetime and broad citation consumers
unfinished. R2 corrects output lifetime/PDF admission, supplies foreign-tenant
proof, and completes visual/tabular references plus the newly approved saved
consumed/attachment mapping. Six and seven are closed; the other five prior
findings remain closed. This is substantial convergence, not a requirement
expansion or an automatic round-limit failure.

The only remaining correction is the same complete-payload accounting cause:
the later citation stage adds memory after the earlier stage seals the charge.
Image/table reference emission now makes that omitted allocation concrete.
Treat it as incomplete shared-owner accounting within FIND-2; do not reopen
the working citation/persistence flow, demand another architecture, or label
the maintainer's approved attachment addition as a newly discovered defect.
A bounded R3 should finish reference admission/retention and its focused proof.
