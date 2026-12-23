# TASK-001-R1 — Finish offline Citation Index and benchmark coverage

Remediate [TASK-001](../../tasks/TASK-001-server-citation-index.md) under [SPEC-server-citation-index revision 1](../../spec.md). Base `7583880a48539519a6f202cf4afb644251ed9981`, reviewed candidate `fb90e870f5c5acffb8007dcb7acf2431b991798a`. See [independent validation](findings-validation.md) and [verdict](verdict.md) for scope and prior closures.

## FIND-001-1 · REQ-003 · Budget evidence locations before allocation

The extraction itself is charged. Building the owned location list still repeats a long JSON ancestor for every leaf before workspace admission. The validator retains the list without a charge, and inspection can materialize the whole list before returning one page. See [server evidence](server-proof.md) for the expansion example and affected consumers.

Correct the shared unit producer in wyrd-extract. Avoid unnecessary materialization or use the existing ledger before growing buffers and retain the charge while any consumer owns them. Cover workspace, validator, inspection and fallback line handling. Preserve precise original locations and quote handling. Do not add estimates, reserve the entire configured maximum, or duplicate the canonical model.

Use a long JSON key with many short leaves. Give the process room for the tree but too little for the expanded pointers. Prove admission precedes growth, release on failure and on last use, and successful retry. A refused allocation must report Busy without rejecting a valid citation. Verify pagination or bounded traversal if it avoids the expansion. Check both memory hits and reloaded data.

**Evidence.** Before correction the validator returned `Ok([None])` with
only 128 KiB free for more than 512 KiB of pointer text. After correction
`pg_citation_index.rs:1411–1481` passed on both a memory hit and a reload.
It checks Busy, rollback, one successful publication and a valid retry.
`wyrd-extract/src/units.rs:46–78,193–251,306` uses the process charge for
each vector growth, pointer and text allocation. The refusal probe observes
the length pass but no output pass. Office fields come directly from the
typed document. Line quotes span borrowed lines without allocating a joined
range. The extractor suite covers empty fields, exact coordinates and
overlapping matches. `workspace/tests.rs:1936` verifies escaped keys, retry
and last-reader release. `inspection.rs:995` verifies refusal and release
while selecting from the expanded document. Inspection still projects
the full charged document before paging. It can return Busy even when a
single page alone would fit.

**Iteration diagnosis.** The traced hosted run and isolated rerun failed in
`input_units_stay_charged_until_released` at the first selected view under
pressure. The independent diagnosis found that `Decoder::visit_map` held
four temporary pairs for two fields while admitting the final ordered map.
Start temporary pairs at one, preserve the existing array growth policy,
and include the retained workspace owner in admission. Keep the original
pressure and lifetime assertions. Clippy also flagged a missing statement
terminator in the DOCX projection. Clippy's two byte-count casts in evidence and inspection now use checked conversion.
The unchanged two-reader test then passed. The traced `fs.extract` rerun
held 14,960 bytes against an expected 14,912. The independent diagnostic
identified the additional 48 bytes as the one live `EvidenceUnits` owner.
The exact equality now includes its type size alongside the 128 entries,
slot names and text. Scratch and zero-after-drop checks are unchanged.

## FIND-001-10 · REQ-001, REQ-003, REQ-004 · Reload every valid published index

The cold writer can publish a sparse CSV whose serialized structural overhead exceeds the reader's text-derived cap. The reader discards it and repeats extraction on every nonretained lookup. Align the persistent writer and bounded reader in hosted/index.rs while retaining admission, corruption handling and existing document limits. Do not reject currently supported inputs or relax the process budget.

Use a scaled sparse CSV case with explicit limits at the index owner. Disable retention through the existing test configuration. Verify equal canonical output on restart, one total extraction and successful PUT, then one storage hit with no repeated create attempt. Continue to reject unsafe stored bodies.

**Evidence.** `hosted/index.rs:295–322` admits the actual GET length before
reserving or reading the body and checks each chunk and the final length.
`hosted/index/tests.rs:449,504` passed. A 4,096 × 96 empty-cell CSV under
a 1 KiB text limit with zero retention yields one cold extraction and PUT,
then an equal output from storage after restart with no additional PUT.
A body one byte over the available budget returns Busy. With room restored,
malformed bytes fall through to the original source.

## FIND-001-11 · REQ-001–003 · Share work across authorized aliases

The validator reuses work by slot. Two slots with the same verified bytes can each fetch the same index when the result exceeds retention. Reuse by the existing tenant, verified digest and profile identity within validation. Resolve authorization and source integrity independently for each slot. Keep selections and citation identities local to the slot.

Extend the per-document budget case in pg_citation_index.rs with one and many distinct aliases in a single validation and disabled retention. Check one cold GET and one PUT, then one warm storage GET and zero PUTs in a later validation. Assert the same correct classifications and zero incremental SQL or Bifrost reads. Include denied or restricted aliases and distinct profiles so sharing cannot widen access.

**Evidence.** The regression initially observed 100 GETs for 50 aliases,
including 49 redundant storage hits. `hosted/evidence.rs:242,1061` checks
each source before sharing the charged projection. Within one validation
the tenant, extractor version and limits are fixed, so the verified digest
and format distinguish document keys. `pg_citation_index.rs:1163,1317–1401`
passed at 1 and 50 slots. The later source reuse check in TASK-001 entry 3
supersedes the original per-alias source read counts. One authorized object
now needs one source GET across both validations when retained. Each validation
uses one index GET, one PUT only on cold build and zero incremental SQL,
Bifrost or public HTTP reads. Identical bytes as text and JSON stay distinct,
and an invalid PDF and an unpinned slot are refused.

## FIND-001-12 · REQ-009 · Compare the complete authored request

The raw control comparison in [the SDK review](sdk-proof.md) overlooks text before the final question and in the CSV wrapper. No production request mismatch was observed. In the Python benchmark unit test, account for every authored message and text part, distinguishing the exact expected corpus bytes and labels from instructions. Retain provider-specific document transport and the existing mock journey. Demonstrate that a hint in a separate part or inside the wrapper fails while legitimate requests pass.

**Evidence.** `sdks/wyrd-sdk-python/tests/unit/test_policy_citations_benchmark.py:421–480,582–626`
checks the complete user message and every provider-specific PDF, label,
CSV and question part. All 14 offline tests passed. A separate in-memory
mutation check on captured OpenAI, Anthropic and Gemini requests added
another user message, an earlier hint, a CSV wrapper hint, a changed PDF
label or altered PDF bytes. The previous comparison accepted all 15
mutations. The new comparison rejected all 15 and accepted the originals.
Only test code changed for this finding.

## Focused verification

Run the existing commands in TASK-001 entries 1, 3, 4 and 7 with the new exact selectors recorded alongside the applicable evidence. Include the wyrd-extract library, hosted index, workspace, inspection and evidence cases, the managed PostgreSQL citation index tests and the Python offline benchmark unit file. Rerun format and lint for changed languages and relevant boundary checks. Keep the live pilot deferred. No migration, production benchmark rewrite, new emulator or client extraction path is needed.

### Offline results

The tested source tree is `751cf4148125010ac745ef2b012376186002d9da`
over the reviewed candidate above. This local Git tree records the 14
source and test files changed for remediation and excludes review reports.
The branch remains at `2c78f0604`. No commit was made.

The following groups passed. The command references point to the
[original task](../../tasks/TASK-001-server-citation-index.md).

| Scope | Result | Reproduction |
| --- | --- | --- |
| Shared producer and engine | 23 extractor tests, 59 engine tests | Entry 3 library commands |
| Hosted consumers | 60 tests including the memory, sparse CSV, malformed object and last-reader cases | Combined hosted selector below, covering entries 3 and 4 |
| Managed PostgreSQL | 9 Citation Index tests, hosted File and durable verifier tests | Integration selector below, including both new regression scenarios |
| Rebuilt SDK journeys | 4 Rust, 11 Python and 3 TypeScript tests | Entry 1 build and journey commands |
| Storage matrix | 26 cases including GCS and Azure multipart and misleading hashes | Entry 3 storage command |
| Offline benchmark | 14 tests, plus the WyrdTestServer case in the Python journeys | Entry 7 unit command and entry 1 Python selection |

```sh
mise exec -- cargo nextest run --locked -p wyrd-server --lib --features test-support --no-fail-fast -E 'test(/hosted::evidence::tests::/) | test(/hosted::index::tests::/) | test(/hosted::workspace::tests::/) | test(/hosted::inspection::tests::/) | test(/^verification::state::tests::/) | test(/hosted::blocks::tests::/)'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-server --test integration --test-threads=1 --no-fail-fast -E "test(/^pg_citation_index::/) | test(=pg_hosted_files::extract_action_returns_locked_shape) | test(=pg_durable_verifier_work::terminal_selection_and_inspection_use_run_state)"'
```

The source audit found no new or moved PostgreSQL, Bifrost, public HTTP,
Scribe or Vault waits. The only index storage waits remain the spec's
one read on a memory miss and create on a cold build. Alias reuse removes
repeated reads after each source is independently verified. No migration,
client parser, emulator change, new ignore or lint suppression was introduced.
GCS generation-precondition coverage remains cloud-only. The live pilot
was explicitly deferred. This is implementation evidence for offline
remediation and does not grant independent acceptance.

Rust formatting and workspace lints, the focused Clippy and server harness
checks in entry 3, dependency and tenant isolation checks, Python formatting,
lint, stubs and types, TypeScript type checks, `git diff --check` and the
tracked and untracked scope audit passed. No public schema changed.
