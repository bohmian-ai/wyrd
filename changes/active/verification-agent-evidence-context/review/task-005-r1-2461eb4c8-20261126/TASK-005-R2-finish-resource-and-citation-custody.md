---
id: TASK-005-R2
kind: remediation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 10
requirements: [REQ-013, REQ-015, REQ-016]
original_task: TASK-005
findings: [FIND-TASK-005-2, FIND-TASK-005-6, FIND-TASK-005-7]
---

# Finish inspection memory ownership and usable citation custody

A reviewer must be able to inspect a plot or table within the shared memory
budget, cite what it consumed, and later resolve that accepted citation to the
exact original. Complete those flows and prove foreign-tenant handle refusal.
Saved citations must identify both dynamically consumed files and engine-created
attachments without reconstructing their meaning from tool calls. Preserve the
five findings closed by R1.

## Subject and existing authority

Original [TASK-005](../../tasks/TASK-005-artifact-inspection.md), prior
[R1 task](../task-005-b4e1ed363-20261125/TASK-005-R1-complete-artifact-inspection.md),
current [verdict](verdict.md) and
[validated findings](findings-validation.md#retained-findings) supply context,
exact locations, diagnosed causes and evidence. Prior candidate:
`b4e1ed3632c8190681773f67fa1d6f3e615e316b`; reviewed R1 candidate:
`2461eb4c8bd63fa960c3633ee1ce826a5a5cd581`; original base:
`512b8cbbab58d2043be9fb2c37a1506756d6d189`.

The revision-10 label preserves the original assignment; reviewed committed
approved behavior is revision 9 plus the explicit Agent-only and accepted-run
authority decisions recorded in the verdict. Existing exact-source
citation/custody and shared resource authority define the corrections below.

On 2026-11-26, the maintainer explicitly approved saving each citation slot's
association with its exact original file, covering both `consumed_<n>` and
engine-created `attachment_<n>` slots through the shared recording owner.
This authorizes the persisted evidence change needed for that association;
it does not prescribe a new public field, table or parallel store. The
attachment coverage is a maintainer-approved scope supplement, not another
independently discovered finding. Historical review reports remain unchanged.

## Bounded corrections and closure scenarios

### Retain charges with inspection content — FIND-TASK-005-2

REQ-016 and R1 item 2 remain incomplete. Source charges now survive the read,
but local selection charges drop while returned pixels/cells/text remain live.
PDF dimensions also clone and parse the whole input before working admission.
Root cause: accounting follows the reader function's lifetime instead of the
allocated content's lifetime. `Selected` returns values/media without their
local charge, and `ToolOutput`/delivery carries them onward without an accounted
ownership transfer. Separately, the PDF dimensions probe materializes a cloned,
parsed document before the caller reserves working memory. These are
existing-owner lifetime/admission defects, not a request for larger arbitrary
multipliers or allocator benchmarks.

Complete managed ownership across selection, hosted output and the actual
consumer. Transfer existing ByteLedger/ByteCharge ownership with retained
content; admit PDF copies/parser state before materialization. Keep Busy
propagation and avoid a second ledger.

Closure: retain returned selected/hosted content and observe an appropriate
nonzero charge until release or an accounted ownership transfer. Correct the
existing test that expects zero usage while returned media is still held;
that expectation preserves the defect. Verify release on success, failure and
cancellation. A PDF with insufficient capacity must be
refused before unadmitted cloning/parsing. Keep a real hosted capacity refusal
that delivers no image to the model. Use focused owner tests plus the existing
hosted Artifact integration boundary; source/working-only tests do not prove
returned-content lifetime.

### Prove foreign-tenant handles deliver no content — FIND-TASK-005-6

REQ-015 and R1 item 6 explicitly assign invocation/tenant isolation. The new
per-attempt map, distinct-map unit test and later-run refusal are credible
implementation evidence. The second-tenant hosted consumer is unexercised;
this is an evidence gap, not an asserted leak.

The existing journey changes the run but keeps the tenant, so it never drives
the required second-tenant wiring. There is no diagnosed production root cause
to patch for this finding.

Extend the existing registered-server journey: tenant A obtains an admitted
file handle; an actual hosted Agent under tenant B tries it. Assert the source
refusal and that no selected cells/text/media reach B's model. Preserve the
same-attempt positive selection and exact acquisition permissions. No production
change is justified solely to satisfy this missing proof; no tenant-by-format
test matrix is needed.

### Complete citations from consumption through recorded readback — FIND-TASK-005-7

REQ-015–016 and R1 item 7 remain incomplete in two connected consumers, with
the attachment persistence coverage now explicitly approved above.

The first root cause is a text-only reference contract: only `TextUnit` carries
an issued reference, and hosted `artifacts.open` calls `cite_units` only for
text. Image/table selections never enter evidence admission/reference issuance,
although the citation-required judge switches to reference mode whenever
artifacts.open is available. The passing CSV citation journey selects text and
therefore misses both other content variants.

The second root cause is the recording owner's assumption that evidence means
declared caller inputs. The engine returns the exact associations for consumed
and attachment slots, but direct recording filters evidence to declared input
names. Stored output omits evidence because the input record owns it. Thus
the only evidence record loses the association while the saved citation keeps
the slot name. Immediate verdict assertions miss this loss because they do
not reload the saved result.

Extend existing open/evidence/reference issuance to consumed image and table
selections, using suitable original locators and exact identities. Preserve
the slot-to-original association for both dynamically consumed files and
engine-created attachments through existing result/input custody recording
and read owners. Save it as part of the execution's recorded evidence, using
the existing exact declarations to identify Artifact version/UID and file path;
keep the citation's source locator. A saved `consumed_1, line 2` must resolve
directly to the exact file, as must a saved attachment citation. A tool-argument
log plus output digest does not replace that association, particularly for
workspace opens. Extend the shared owner once for both slot origins rather
than adding another caller-specific exception. Preserve declared-input meaning,
tenant authorization and the existing asynchronous recording path; do not
create a parallel citation/capture store. The persisted mapping is approved;
only a separate concrete locked-contract conflict requires another decision.

Closure: a real citation-required check discovers and opens a prior output
as plot pixels, and another bounded selection as ordered table cells; each
produces an accepted issued citation to the exact consumed source/location.
Keep invented, unopened, expired and foreign references refused.

For persistence, a real direct verification must consume an independently
discovered original and use an engine-selected Artifact attachment. After
completion, normal recording visibility and scratch cleanup, reload the saved
details and resolve citations from both slot origins to their exact Card
version/UID, file path and cited location using recorded evidence alone.
Include multiple originals and an ordinary declared input: slot identities
must stay distinct and the declared input must still resolve unchanged.
Exercise other execution writers/readers affected by the same shared-owner
correction with their existing focused journeys. Do not infer mappings from
slot numbering or tool-call order. Reuse the existing Python judge and
Artifact attachment fixtures; unit reference logic or immediate in-memory
outcomes cannot substitute for persisted readback.

## Preserved behavior and non-goals

Keep schema, GIF disposal, cursor limits, PDF/TIFF pixels and retention
limitations closed; preserve exact transfer verification, no overwrite,
tenant/source authority, delayed-CI resume and registered MCP transport.
Actual compaction testing remains TASK-007. Do not add standalone artifact
surfaces, mid-run grant refresh, new retention policy, arbitrary URL fetching,
another citation/capture engine, or unrelated TASK-004 changes. No historical
RED recreation or benchmark is required.

The approved attachment mapping correction is in scope; unrelated attachment
selection, execution or authorization changes are not.

## Focused verification and handoff

Run each affected/new test by its confirmed actual name through existing mise
runners. These are runner shapes, not executed commands or invented new names:

```bash
mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(=<confirmed-resource-test>)'
mise exec -- cargo nextest run --locked -p vala-verify --lib -E 'test(=<confirmed-consumer-test>)'
mise exec -- cargo nextest run --locked -p wyrd-loader --lib -E 'test(=<confirmed-reader-test>)'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/test_verifier_building_blocks.py -k <confirmed-focused-selector>'
```

Run only the affected Rust owner selectors; use the existing real hosted
integration runner for the capacity-refusal check. Record exact commands,
assertions, candidate identity, results and limitations. Apply affected Rust
format/lints, Python formatting/lints/typecheck, check:tenant-isolation for the
admission/custody seam, codegen:check for changed contracts, docs:check for
changed documented behavior, and check:deps only if dependencies change.
No full journey suite or broad gate is added to this bounded remediation.

Return evidence to the caller. Do not launch implementation reviews, commit,
push, merge or deploy as part of this task.
