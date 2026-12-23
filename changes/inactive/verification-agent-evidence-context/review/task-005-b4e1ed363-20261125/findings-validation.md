# TASK-005 findings validation

Recommended verdict: **FIX_REQUIRED**.

Reviewed base `512b8cbbab58d2043be9fb2c37a1506756d6d189` and candidate
`b4e1ed3632c8190681773f67fa1d6f3e615e316b`. TASK-005 was read at the candidate
only. Its scenario order is the restored order. Read the direct range diff,
all three discovery reports, relevant candidate source and downstream consumers,
approved Artifact tool design, requirement text, root and nested rules, testing
and workflow references. CodeGraph was used before source tracing.

The candidate contains approved spec revision 9 while TASK-005 says revision
10; the unrelated working-tree spec says revision 15. The current user's
explicit decisions govern this audit: artifact tools are Agent-only; accepted
run authority lasts until its deadline, and grant revocation applies to the next
run. No finding requests standalone projections or mid-run grant refresh. These
settled decisions permit reviewing the unchanged assigned inspection promises;
the revision label discrepancy is recorded, not used as an invented blocker.

## Independent coverage reconciliation

The primary report covers assigned behavior and repository rules. The domain
report independently covers authorization, tenancy, verified transfer, cleanup
and retained-source custody. The invariant report covers readers, cursors,
resource admission and model media/schema delivery. Those are the material
specialist boundaries: no new coordination schema, deployment topology or broad
owner replacement requires another specialist. Existing Tracking, remote MCP,
provider and citation owners were traced across the task seams. No selected
report is missing. This validator found no new blocker requiring another
independent discovery pass.

| Requirement / existing scenarios | Implementation, assertions and evidence reconciled | Result |
| --- | --- | --- |
| REQ-007, REQ-014; scenario 2 discovery and exact output | Hosted dispatch reuses Tracking search/artifacts and existing descriptor definitions. The Python discovery journey publishes actual Runs and Artifacts, checks recording-complete/source/exact output identity, empty search, continuation unaffected by a later Run, verified receipt, cells delivered to model and modification invalidation. Task records focused GREEN. | PASS for discovery and identity; accepted source citations remain FIND-TASK-005-7. |
| REQ-013, REQ-015; scenario 1 mounted image/table | Shared Selection reads exact Artifact and workspace sources. Captured provider requests contain original PNG bytes, exact crop pixels and ordered CSV cells; identity/digest and continuation are asserted. Listing sends no image. | PASS for the exercised media transport; source memory boundary fails FIND-TASK-005-2. |
| REQ-015–016; scenario 3 delayed publication | Real queued GitHub review waits, receives matching public publication, resumes through the existing admitted-input reader; mismatch/format/wrong commit/conflict asserted. Shared media transport is separately exercised in scenario 1. Existing deferred tests cover tenant/deadline dependencies. | PASS for CI format/publication seam. |
| REQ-015; scenario 4 selection discovery and named formats | GIF frame, XLSX sheet, auto, text/document/HTML parse paths have real-server assertions. The advertised schema excludes these calls, GIF disposal can misrender, and specifically promised PDF/TIFF image pages are absent. | FAIL: FIND-TASK-005-1, -3, -5. |
| REQ-016; scenarios 1/4 selection limits and continuation | Ordinary list default/max and table/text continuations are asserted. Table cursors permit an altered row limit above 200. Source and decoder charges do not cover retained bytes. | FAIL: FIND-TASK-005-2, -4. |
| REQ-014–016; scenarios 2/5 transfer and authority | Real-storage download test verifies exact bytes and rejects missing read authority, foreign tenant, changed/appended/truncated objects with no placed bytes. Workspace tests cover traversal, symlink escape, budget refusal, staging drop and no-clobber race. Python next-run revocation test prevents a new model request. | PASS for tested custody and accepted-authority semantics; retention is separate FIND-TASK-005-8. |
| REQ-013, REQ-015–016; scenario 6 external content | Registered fixture receives actual calls; upstream pagination, structured cells, thumbnail and downscaled plot reach provider; exact Mcp/tool/digests recorded; denied get_artifact sends nothing upstream. This proves direct remote results but no admitted external-file source for artifacts.open. | FAIL for FIND-TASK-005-6; PASS for exercised direct remote media result path. |
| REQ-015–016; scenarios 2/5/6 evidence consumer | Open results carry identity and locations, but no issued/admitted citation reaches a citation-requiring check for newly discovered sources. Retention and unavailable-retention result are explicitly unproved. | FAIL: FIND-TASK-005-7, -8. |

## Retained findings

### FIND-TASK-005-1 — INCORRECT: advertised schema excludes implemented selections

**Proposals:** B-01 and INV-1, CONFIRMED and consolidated.

**Authority:** REQ-015 typed page/frame/sheet/text/auto selections; Agent-first
and `agent_docs/agent-surfaces.md` truthful tool schemas.

**Location:** `crates/wyrd/wyrd-server/src/verification/hosted/tools.rs:1383–1417`,
descriptor supplied through `Builtin::input_schema`; authoritative alternatives
are in `crates/wyrd-spec/src/registry/inspection.rs:187–196`.

An Agent receiving artifacts.open's schema cannot validly request GIF frame 2,
a named XLSX sheet, text or auto. The closed schema permits only image.crop and
table.columns/limit/cursor; page, sheet and text are forbidden, and its object
type rejects the actual `"auto"` wire form. The parser accepts them, but the
mixed-format journey scripts those arguments without asserting schema validity
(`test_verifier_building_blocks.py:2667–2681`). Thus passing parser journeys do
not establish that the model-facing contract exposes the behavior.

**Correction/closure:** update the existing hosted descriptor and description
from or consistently with the shared contract. Assert the provider-advertised
schema accepts every supported request form, including auto, then keep the real
hosted pixels/cells/text assertions. No standalone surface is required.

### FIND-TASK-005-2 — VIOLATION: source and inspection memory escapes managed admission

**Proposal:** INV-2, CONFIRMED.

**Authority:** REQ-016 existing memory ceilings and
`architecture/wyrd-design.md` hosted capacity: one shared process ledger, no
double promises, actual materialized retained buffers charged, Busy on refusal.

**Location:** `hosted/tools.rs:655–712`, especially 661 and 665–670;
`hosted/inspection.rs:30–33,94–155`; `hosted/evidence.rs:96–106,622–633`.

Opening an ordinary large image/table/document under concurrent memory demand
must retain its charge while the bytes exist. Instead, moving `loaded.bytes`
out at line 661 drops `Loaded.charge` at that match arm's end, before selection
uses those bytes. Workspace reads allocate a whole uncharged Vec; decode,
crop/resize/encoding buffers are also uncharged. A fixed 16-megapixel cap does
not admit those allocations against concurrent process demand. A CPU turn is
not a memory reservation. Memory can consequently be promised again while
inspection still holds it; the explicit bounded-memory guarantee is violated.

**Correction/closure:** keep the existing source charge with the bytes and use
existing managed-memory mechanisms for workspace/materialized selection buffers
through their actual ownership lifetimes. Preserve Busy propagation. Focused
owner tests must observe the charge during retained work, refusal with
insufficient capacity, and release on success/failure/cancellation; one hosted
negative flow must prove refused capacity sends no image to the model. This is
an accounting correction, not an RSS benchmark or a new resource subsystem.

### FIND-TASK-005-3 — INCORRECT: GIF frame disposal silently misrenders pixels

**Proposal:** INV-3, CONFIRMED; correction wording narrowed to correct rendering
or explicit unsupported refusal rather than silently presenting wrong pixels.

**Authority:** REQ-015 actual selected frame pixels and honest limitations.

**Location:** `crates/shared/wyrd-loader/src/inspect.rs:145–200`, notably the
disposal omission at 152–153 and unconditional accumulating canvas at 162–177;
hosted Selection::image emits no such limitation.

A standard GIF using partial frames and Background/Previous disposal can leave
an earlier red patch in a later frame that should have cleared/restored it.
gif_frame never consults disposal metadata, so the model receives incorrect
pixels identified as the requested frame. The recorded limitation in TASK-005
is not returned to that model. Existing fixtures use full opaque frames
(`test_verifier_building_blocks.py:2628–2635`) and cannot detect this case.

**Correction/closure:** fix composition at the shared reader, or explicitly
refuse disposal semantics that cannot be rendered correctly. Reader tests need
partial frames with Background/Previous; a hosted readback must demonstrate
correct later-frame pixels or the explicit refusal, never successful stale
pixels. No additional image format is implied.

### FIND-TASK-005-4 — VIOLATION: altered continuation bypasses the 200-row maximum

**Proposal:** INV-4, CONFIRMED.

**Authority:** REQ-016 maximum 200 table rows and preserved source/query.

**Location:** `hosted/inspection.rs:180–215,479–523`;
`wyrd-loader/src/inspect.rs:319–351` consumes that unchecked limit.

For a CSV with at least 201 small rows, a caller can decode the URL-safe-base64
JSON cursor, retain its returned digest, change limit to 201, and submit that
string as the cursor alone. The normal argument path clamps to 200, but the
cursor path only checks digest and uses the decoded limit directly. The result
can contain 201 rows within the byte limit. This is a concrete bypass of a
mandatory safety boundary through a schema-valid cursor, not a demand for
cryptographic cursor infrastructure.

**Correction/closure:** validate decoded positions against the same limits and
valid-position invariants before reading. A focused reader/hosted test using
201 tiny rows and altered cursor must be refused or remain capped at 200;
ordinary continuation must still preserve source and projection. Reuse the
existing refusal and pagination owners.

### FIND-TASK-005-5 — MISSING: named PDF/TIFF page-to-pixel conversion is absent

**Proposal:** B-02, CONFIRMED; invariant review's general unsupported-format
interpretation is not retained.

**Authority:** REQ-015 specifically requires bounded selected-page PDF/TIFF
conversion. Approved `design/agent-evidence-tools.md`, “Approved open input and
output,” repeats that requirement where native image consumption is unavailable.

**Location:** `hosted/inspection.rs:94–98` accepts image only for PNG/JPEG/GIF;
`wyrd-spec/src/registry/inspection.rs:93–106` advertises PDF only as text and has
no TIFF. Scenario 4 explicitly records the missing capability.

A reviewer opening a plot on a selected PDF/TIFF page cannot receive the
required pixels: PDF image is refused and TIFF has no reader. PDF text is not
visual plot content. The mixed-format journey asserts the PDF refusal instead
of the named required outcome. The later generic instruction to report
unsupported formats does not waive the same paragraph's specific promise to
convert PDF/TIFF; the approved design independently resolves that reading.
The user's limitations acknowledge absence but do not explicitly remove scope.

**Correction/closure:** implement bounded selected-page conversion at the shared
reader owner, extending the format contract only as needed. A focused hosted
journey must deliver actual selected PDF/TIFF page pixels, exact source/digest
and selection, with reader bounds/invalid-page negatives. Reuse extraction and
managed resource owners; no OCR or browser execution. Removing this promise
instead requires an explicit approved scope revision, not a review waiver.

### FIND-TASK-005-6 — MISSING: artifacts.open has no admitted external-file source

**Proposal:** B-03, CONFIRMED.

**Authority:** REQ-015 explicitly accepts an invocation/tenant-bound external
file handle; approved tool design supplies the same tagged external source.

**Location:** `wyrd-spec/src/registry/inspection.rs:162–170` defines only
Artifact/Workspace; `hosted/tools.rs:655–696` exhaustively resolves those two.
remote_output bounds direct upstream media, not an external-file source.

When an operator-registered MCP exposes accessible file content and the Agent
needs a crop/frame/table/text selection, there is no handle admission or open
form for that source. Scenario 6 receives upstream already-rendered images and
structured cells directly. It establishes media delivery but cannot establish
the separately named external-file selection workflow.

**Correction/closure:** extend the existing registered MCP/source-custody
boundary to admit an opaque, tenant/invocation/integration-bound accessible
source and resolve it through Selection. Preserve external identity and digest.
A registered fixture must issue/admit the source and drive open to actual
selected provider content; foreign tenant/invocation handles must return no
source bytes. No arbitrary URL fetch, MLflow-specific adapter or automatic
native Run/Card import.

### FIND-TASK-005-7 — MISSING: discovered sources cannot reach accepted citations

**Proposal:** B-04, CONFIRMED.

**Authority:** REQ-015 returns citations and exact consumed locations; REQ-016
retains references. Approved tool design explicitly calls for server-issued
references and lazy dynamic admission through existing custody.

**Location:** `hosted/tools.rs:713–726` returns metadata without reference
issuance; `vala-verify/src/blocks/agent.rs:633–638,766–790,807–820` establishes
declared reachable slots, resolves only issued references and rejects unreachable
slots. `wyrd-spec/src/verification/execution.rs:1867–1880` citations name slots.

A citation-requiring check that discovers an unrelated prior Run's Artifact can
read its bytes, but open does not admit the new source or issue a reference via
EvidenceReferences. A fabricated reference is rejected; a newly named slot is
unreachable. Returning Card/path/digest in ordinary JSON cannot satisfy the
existing accepted-citation consumer. New journeys use probe step actions and
echo metadata, bypassing that seam.

**Correction/closure:** extend the existing evidence admission/reference and
citation owner for dynamically consumed exact sources. A real citation-requiring
check must discover/open prior output, return an issued consumed-location
citation and have that citation accepted. Unconsumed, foreign or invented
references remain refused. Reuse custody, not a second citation/capture pipeline.

### FIND-TASK-005-8 — EVIDENCE_GAP: retention and unavailable-retention behavior is unproved

**Proposal:** DOMAIN-1, CONFIRMED as an evidence gap, not an assertion that all
retention implementation is absent.

**Authority:** REQ-016 retains consumed originals/references according to
existing capture policy and reports retention limitations honestly; owning
Artifact inspection architecture repeats that boundary.

**Location:** TASK-005 scenario 5 explicitly marks both unproved;
`hosted/tools.rs:713–726` returns selection-produced limitations;
`hosted/workspace.rs:501–535` cleans scratch. Existing tool-call digest records
do not demonstrate a retained rereadable original or usable exact reference.

When consumed workspace/external content is no longer active, the review lacks
proof that the configured capture policy leaves the exact source/reference
rereadable, or explicitly reports that it cannot. The test named retained output
only proves revocation on a fresh run. Thus the handoff to later rereads is
unestablished even if ordinary native Artifact storage remains durable.

**Correction/closure:** provide a focused hosted custody/capture journey proving
usable exact retained source/reference after temporary content is unavailable,
and an explicit model-visible limitation when policy cannot retain it. Existing
exact Artifact references may suffice where policy permits; no new retention
policy is requested. Change production only if that focused proof exposes a
missing behavior. Actual compaction trigger testing remains TASK-007.

## Focused remediation runners and affected checks

Use existing `test_verifier_building_blocks.py`/Probe and registered fixture for
the hosted schema, selected page/frame/external source, citation and retention
journeys. Extend the existing mixed-format journey where suitable; add small
separate flows only for distinct citation/capture/authority outcomes. Run each
actual affected/new pytest test with its confirmed node ID or exact `-k` selector
through the existing wrapper:

```bash
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/test_verifier_building_blocks.py -k <confirmed-focused-selector>'
```

Run each named/new shared reader test with its confirmed fully qualified name:

```bash
mise exec -- cargo nextest run --locked -p wyrd-loader --lib -E 'test(=<confirmed-reader-test>)'
mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(=<confirmed-hosted-test>)'
```

FIND-1 needs provider-request schema assertions (plus ordinary hosted journey);
FIND-2 needs owner accounting/failure/cancellation tests and hosted no-delivery
negative; FIND-3 shared composition and hosted readback; FIND-4 decoded-position
test and hosted row-cap negative; FIND-5 shared page bounds and hosted pixels;
FIND-6 registered MCP admission/open plus foreign-handle negative; FIND-7 real
check/citation acceptance and refusal; FIND-8 custody/capture lifecycle proof.
These are corrections to existing scenarios/requirements, not additional
product scope. Confirm new test names after implementation; the placeholders
above are runner shapes, not executed commands or invented test identities.

Affected checks: fmt/lints for Rust; py:format/py:lints/py:typecheck for touched
journeys/stubs; codegen:check for changed typed contracts; docs:check for changed
selection/limitation documentation and generated docs; check:deps only if format
support changes dependencies; check:tenant-isolation for changed external-source
or evidence admission boundaries. No broad gate, full journey suites, benchmark,
historical RED recreation or unrelated source changes are required by this task
review.

## Verification limits

The validator inspected actual assertions and candidate execution records, not
only names or the supplied completion summary. Recorded task GREEN commands and
caller-reported 56 Python, 50 hosted library and 21 pg tests support the passing
rows, with the caller's reported formatting/lint/type/codegen/docs/boundary gates.
No reviewer reran those tests against a reconstructed candidate environment:
the shared checkout has unrelated dependency/workflow/spec modifications. Such
a local build would not be pinned-candidate proof. No behavioral execution,
measurement or benchmark is claimed here. Source-backed defects 1–7 are
independently traced; finding 8 is deliberately limited to missing proof.
Historical TDD ordering is not a finding. The root should recheck the candidate
identity before issuing the final verdict.
