# TASK-005-R1 independent validation

Recommended verdict: **FIX_REQUIRED**. Five prior findings close; three remain:
FIND-TASK-005-2, FIND-TASK-005-6 and FIND-TASK-005-7. The remaining FIND-6 issue is
missing required negative proof, not a demonstrated tenant leak.

## Immutable subject and method

Prior candidate: `b4e1ed3632c8190681773f67fa1d6f3e615e316b`.
Candidate: `2461eb4c8bd63fa960c3633ee1ce826a5a5cd581`.
Cumulative original base: `512b8cbbab58d2043be9fb2c37a1506756d6d189`.
Read `git diff b4e1ed363 2461eb4c8`, including the first fix commit
`1c6ea93bf`; using that first fix as an exclusive base would omit four fixes.
The candidate is a descendant of the prior candidate. No rebase correspondence
is needed. TASK-005 was read at this candidate only.

Read the original task, prior verdict/validation and R1 remediation, current
skill/workflow, contributor and relevant nested rules, testing references,
committed REQ-007 and REQ-013–016, approved Artifact tool design and owning
Artifact inspection, hosted capacity and verification recording authority.
CodeGraph preceded targeted source tracing. Independently checked the changed
owners, downstream consumers and actual assertions, then reconciled both new
specialist reports:

- [Reader/resource report](task-review-invariants.md): material PDF/TIFF
  decoding and memory-accounting changes, plus schema/GIF/cursor closure.
- [Domain report](task-review-domain.md): material external admission,
  authority/isolation, dynamic citation and retained-source consumers.

These specialists cover the material changed boundaries. Unaffected original
proof remains valid for Run discovery, verified original transfer/no overwrite,
ordinary mounted delivery, delayed-CI publication and accepted authority. No new
deployment topology or coordination owner requires another specialist. All
selected reports are present. The image/table citation gap first raised during
validation received a separate focused source check by the domain reviewer;
it remains within the original FIND-7 cause. No unvalidated new finding is
retained.

The committed spec remains revision 9, while TASK-005/R1 label their assignment
revision 10 and the unrelated working-tree spec is newer. The prior review's
settled maintainer decisions remain controlling: Agent-only artifact tools;
accepted run authority through the deadline and next-run grant revocation.
Neither that metadata discrepancy nor missing historical RED is a blocker.
The implementer's unconfirmed FIND-7 question does not supply approval for new
behavior. Existing approved exact-source citation/custody requirements settle
the gaps below without requiring the review to invent a persisted field.

The range also includes Arrow/Parquet pin updates from the earlier TASK-004
work, besides the new hayro/tiff dependencies. This review records that
collateral dependency context; it does not claim a new full Arrow-fork audit or
reopen unrelated TASK-004 obligations without a concrete affected regression.

## Reconciled closure matrix

This is the remediation verdict's coverage matrix; detailed original passing
rows remain in the prior validation record.

| Prior finding / requirement / original scenarios | Changed implementation and actual proof inspected | Result |
| --- | --- | --- |
| FIND-1; REQ-015; 1/4 | Existing descriptor now includes auto, image page/crop, table sheet/columns/limit/cursor and text page/start/limit/cursor. `open_descriptor_accepts_every_typed_selection` validates the actual descriptor against typed shapes/all source forms and negatives; mixed-format journey sends those forms through hosted provider capture. | PASS — CLOSED. |
| FIND-2; REQ-016; 1/4/6 | Loaded source charge now travels with Artifact bytes; Workspace::opened charges before reading; working reservations and hosted Busy/no-image proof added. Returned selected content still outlives its charge, and PDF dimension parsing allocates before working admission. | FAIL — incomplete correction; retained below. |
| FIND-3; REQ-015; 4 | Shared GIF composition now handles Background/Previous. Partial-frame reader assertions cover both; hosted captured later-frame pixels prove visible disposal behavior. | PASS — CLOSED for original ignored-disposal defect. |
| FIND-4; REQ-016; 4 | Decoded table/text cursors validate positions and the same 1–200 limit. Reader test checks 201/invalid positions and ordinary continuation; hosted negatives plus existing source/projection continuation remain. | PASS — CLOSED. |
| FIND-5; REQ-015–016; 4 | Image supports selected PDF/TIFF pages; ReadKind/MediaFormat/descriptor project formats. Reader tests check pixels, invalid pages and pixel bounds. Real hosted journey captures PDF page-2 pixels and TIFF page-2 crop with source/digest/selection. | PASS — named format capability CLOSED; resource failure is FIND-2. |
| FIND-6; REQ-013, REQ-015–016; 6 | Embedded registered-server resource is admitted with exact Mcp/tool/URI/digest; bounded table cells reach provider by handle. Distinct-map unit and later-run hosted refusal support attempt isolation. Explicit foreign-tenant hosted negative remains absent. | FAIL — original missing implementation corrected; remaining EVIDENCE_GAP below. |
| FIND-7; REQ-015–016; 2/5/6 | Text units issue attempt references and consumed slots; citation-required real check accepts exact lines and rejects expired/invented/unopened citations. Image/table open issues no reference; direct recording removes consumed-slot mappings. | FAIL — partial text closure; retained below. |
| FIND-8; REQ-016; 5 | Downloaded original reference remains accepted after scratch overwrite because validation rereads exact durable Artifact; changed scratch has no original/new refs and explicit unretained limitation. External content reports step-only lifetime. | PASS — original bounded retention/limitation proof gap CLOSED. Actual compaction remains TASK-007; durable citation association remains FIND-7. |

## Retained findings

### FIND-TASK-005-2 — VIOLATION: finish memory ownership through retained outputs and PDF parsing

**Proposal:** invariant report's retained FIND-2, **CONFIRMED with narrowed
supporting evidence**. R1 corrected source lifetime and introduced working
admission, but did not close the entire original memory guarantee.

**Authority:** REQ-016 and `architecture/wyrd-design.md` hosted capacity require
the shared process ledger to cover actual retained buffers, avoid double
promises and refuse capacity before materialization. R1 item 2 explicitly asks
for charges through actual ownership lifetimes.

**Locations:** hosted/inspection.rs:128–132,211,313 and Selected at 39–51;
hosted/tools.rs:757–791; vala-verify blocks/tools.rs:966–1016;
wyrd-loader inspect.rs:46–49,254–256. The memory test at
hosted/inspection.rs:817–821 documents the remaining lifetime.

**Trigger and expected result:** an admitted reviewer opens supported content
while process memory is contended. Its source/working/returned content must
remain accounted until release or an actual accounted ownership transfer.
A PDF's selected page must not cause a whole-source clone and parse before
that materialization is admitted.

**Actual:** image/table/text `_working` charges drop on function return, while
Selected still owns media, rows or text. Selected has no charge; hosted open
turns it into ToolOutput, and downstream serialization/Delivery retains the
value/media without transferring a managed charge. The new unit test asserts
`read.media.is_some()` and zero ledger usage simultaneously. Thus the ledger
can promise those occupied bytes again. Separately, image dimensions for a PDF
call Image::pdf, which clones all input bytes and parses the document before
Selection makes its working reservation; rendering parses/clones again. A
small selected page/result does not admit those whole-document allocations.

**Consequence:** concurrent inspection can consume memory the ledger reports as
free; the source fix and cramped-ledger no-image test do not establish the
required process invariant.

**Smallest correction and closure:** complete managed ownership across the
existing selection/hosted-output/consumer boundary, with charge transfer rather
than premature release; admit PDF materialized copies/parser working state
before allocation. Owner tests must retain returned content and observe a
nonzero charge until drop/transfer, including success/failure/cancellation;
capacity refusal on PDF work must occur before unadmitted materialization.
Keep the real hosted Busy/no-image negative. Reuse ByteLedger/ByteCharge and
existing Busy semantics; no new subsystem or RSS benchmark is requested.

**Validation narrowing:** the specialist's exact claim of simultaneous
12-byte/pixel U16-to-U8 TIFF conversion is not retained without allocator
proof: `Vec::into_iter().map().collect()` may reuse allocation. Nor is a
particular external-map cancellation leak needed to establish this finding;
session/worker settlement complicates that lifetime trace. Supported decoder
buffers still need correct accounting, but this verdict rests on the definite
returned-output lifetime and pre-admission PDF clone paths, not those auxiliary
hypotheses. This rejects unsupported precision without waiving FIND-2.

### FIND-TASK-005-6 — EVIDENCE_GAP: foreign-tenant external-handle refusal lacks the assigned hosted proof

**Proposal:** DOMAIN-R1-3, **CONFIRMED as an evidence gap**; no unauthorized
delivery or map-sharing defect is alleged. The original missing external-source
implementation is corrected.

**Authority:** REQ-015 binds handles to invocation and tenant; R1 item 6
expressly calls for foreign tenant/invocation handles delivering no bytes.
Root AGENTS/TESTING require negative user-visible journey evidence at the
shipped boundary.

**Locations:** Python test_verifier_building_blocks.py:3023–3076; TASK-005
scenario-6 R1 limitation; hosted/tools.rs:261–275,688–705.

**Trigger and expected proof:** tenant A receives an admitted handle; a real
hosted execution under tenant B tries that handle and receives refusal without
cells, text or media reaching B's model.

**Available versus missing:** source proves a fresh ExternalFiles map per
Invocation, unit tests show distinct maps resolve nothing, and the later-run
journey executes that stronger per-attempt boundary. This is credible
structural evidence for the implementation. It does not exercise selection
and wiring of the second tenant through the hosted consumer, which was an
explicit R1 negative scenario and is acknowledged as absent. This is one
missing assigned isolation journey, not a request for a tenant-by-format test
cartesian product or for redundant negative cases on every reader.

**Smallest closure:** extend the existing registered-server hosted journey with
two real tenant contexts, try A's handle in B, and assert source refusal plus
no selected content delivery. Preserve same-attempt positive open and exact
acquisition permissions. No production change is required solely for this gap.

### FIND-TASK-005-7 — MISSING: complete visual/tabular citations and retain their original association

**Proposals:** DOMAIN-R1-1 and DOMAIN-R1-2, **CONFIRMED and consolidated under
the original consumed-source citation/custody cause**. Text-reference issuance
and immediate validation are substantial corrections, but not full closure.

**Authority:** REQ-015 requires opened pixels/cells/text with exact source
identity, consumed locations and citations; REQ-016 requires retained source
references. The approved Artifact tool design's open output and shared
lifecycle explicitly require server-issued references and recording dynamically
consumed sources in existing custody with original locators. R1 item 7 assigns
the downstream accepted-citation seam.

**Locations and first trigger:** hosted/tools.rs:774–776,803–828;
registry/inspection.rs:346–390; vala-verify blocks/agent.rs:497–503,789–817 and
citation_review. A named-Verdict, citation-required judge opens a newly
discovered plot as image pixels or CSV/XLSX rows as table cells.

**Expected versus actual:** it must be able to cite the exact consumed selected
source. Open only issues references for `(Some(original), OpenedContent::Text)`.
Images/tables receive no reference and are never consumed into the citation
owner by this path, although any ArtifactsOpen declaration switches the judge
to the reference-based verdict form. The new judge test opens CSV as text;
that proves text citation acceptance, not citation of the actual image/table
selection. A second text read is a different consumption path and cannot
substitute for selected visual/cell evidence.

**Second trigger and locations:** a direct verify successfully cites a newly
consumed original and a later reader inspects its recorded verification.
components/verification/service.rs:746–753 filters outcome.evidence to declared
target inputs before staging; verification/results.rs:181–189 stores only
requirements/steps in outputs; blocks/tools.rs:941–948,995–997 records arguments
and output digest/size, not reference-to-slot bindings.

**Expected versus actual:** the accepted citation's consumed slot must remain
associated with its exact original. The engine builds that association, but
direct staging discards it. A logged open argument may identify a Card/path,
yet does not identify which consumed slot the returned reference names;
workspace-source arguments carry only local paths. Multiple consumed files and
existing slot names make log inference an inadequate authoritative mapping.
The new journey never reads details to resolve that recorded citation. Existing
attachment behavior does not waive this task's newly assigned consumed-source
custody promise.

**Consequence:** image/table reviewers cannot support their judgment with an
issued citation; even accepted text citations can persist as bare local slot
names whose original association is missing from recorded custody.

**Smallest correction and closure:** extend the existing open/evidence/
reference owner to image/table consumed selections using appropriate locators;
preserve consumed-slot/original associations through existing recording and
read owners. Do not introduce a parallel citation/capture store or prescribe
a new result field in this remediation. Real citation-required journeys must
accept selected plot/table citations, reject unconsumed/invented/foreign
references, and resolve accepted consumed citations to exact originals through
direct verify → recorded details/readback after completion/scratch cleanup.
Use the existing owner representation; if implementation exposes a concrete
locked-contract conflict, raise that actual conflict for approval rather than
treating an unanswered question as approval or accepting lost provenance.

## Focused R2 verification boundaries

- FIND-2: in-module hosted selection/output resource tests for retained charge,
  PDF admission and release/failure/cancellation; existing real hosted
  capacity-refusal/no-image integration path.
- FIND-6: registered-server journey with foreign tenant handle refusal and no
  content delivery; existing same-attempt positive path remains.
- FIND-7: citation-required plot/table journey and direct recorded-source
  readback, with existing forged/expired/unopened refusals retained.

Run each changed/new test by its confirmed exact name, using existing mise
nextest runners for wyrd-loader/wyrd-server/vala-verify as affected, and the
Postgres-wrapped Python integration runner for
test_verifier_building_blocks.py. Record exact actual selectors after writing
tests; no invented future test names or full-suite requirement is added here.
Run affected format/lint/type, contract-generation, tenant-boundary and docs
checks. No historical RED recreation, benchmark, broad gate or unrelated
source change is required.

## Execution and acceptance limits

Inspected actual assertions and candidate task execution records. User/task
report 101 vala-verify, 55 hosted server, 70 loader and 22 Artifact integration
passes, 21 Python artifact journeys and passing listed checks. Those are
implementation execution records, not fresh reviewer runtime results. This
validator ran no Cargo/Python tests. The checkout's implementation/Cargo files
match candidate HEAD, while unrelated workflow/spec/TESTING/mise.lock edits
remain. Diff whitespace check passed; HEAD and reviewed implementation remained
`2461eb4c8bd63fa960c3633ee1ce826a5a5cd581` at validation.

This is the first unsuccessful remediation round: source lifetimes/text
citations improved, but their complete ownership/consumer flow remains
unfinished, and the named cross-tenant proof is still absent. It is not a
finding expansion or automatic round limit. Retain only FIND-2, FIND-6 and
FIND-7 for a bounded R2; preserve the five closed findings and unaffected prior
passing evidence.
