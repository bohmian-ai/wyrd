# TASK-003 remediation revision: independent artifact validation

Result: **validated artifact revision**. The implementation verdict remains
**FIX_REQUIRED**; this report grants no behavioral acceptance or finding closure.

I independently checked the maintainer-approved scope against spec revision 7,
the narrow architecture/storage-design edits, this directory's revised R1 and
verdict, the original finding ledger, and the existing test runners. This is a
fresh validator for the artifact amendment, separate from its author. It is not
a repeated implementation review or a new source-discovery pass.

The immutable implementation subject remains base
`9ab076082308055da7bba61f51460350adfdb175` and candidate
`c1119d57e2fa4e722e08f0fe4c9d801157722bba`. The first review audited revision 6;
the current conversation explicitly approves the revision-7 ownership/schema
correction and remediation edits. Original reports, original task and execution
evidence remain historical records. No new FIND ID is assigned to the approved
scope revision.

## Scope fidelity and consistency

- PostgreSQL retains Card registry operations and Run write coordination.
  Bifrost owns recorded Run lookup, history, output associations, discovery,
  filtering, ranking, paging and completeness. The revised documents prohibit
  tracking-row candidate selection, metadata overlays and completeness fallbacks;
  legitimate Card identity/catalog operations remain available.
- Spec, architecture, design prose and concrete schema consistently define
  `expected_parameter_count`, `expected_metric_rows` and
  `expected_association_rows` as nullable Int64 fields on the existing Run table.
  Running revisions use null; terminal revisions require all three nonnegative
  values, including zero. Definitions distinguish fixed parameter names from all
  metric/association rows and preserve the accepted terminal snapshot on replay.
  Completeness compares visible exact-Run history through the closed sequence,
  not status, latest summaries or maximum sequence alone.
- The schema correction explicitly follows creation-only built-ins: disposable
  test warehouses are rebuilt, without migration/backfill/aliases or authority to
  delete deployed evidence. No extra history table, search engine, public receipt
  protocol or recording subsystem is added.
- Write acknowledgement remains distinct from visibility. Before the first Run
  revision appears, search omits it and get uses the existing not-found result;
  the packet does not claim immediate recorded visibility after an accepted start.
  Failed/truncated queries cannot become successful tracking results, and degraded
  visibility cannot certify completion.
- The same server read owner serves Rust, HTTP, MCP and CLI. The original
  admission, exact-UID, split-acknowledgement, Rust interface, documentation and
  CLI registration corrections remain in scope under their stable finding IDs.

## Proof boundaries

The revised scenarios cover the connected SDK-to-server-to-Bifrost recording and
search flow, all supported filter/ranking semantics, the 1,001-Run boundary,
exact-Experiment continuation, deterministic stable paging, complete-only
selection and per-type missing-row completion evidence. Production-writer staged
rows, production query/decoder assertions and real journeys provide complementary
proof; a query-only fixture is not presented as a user journey.

Executable read independence has an explicit server-tier fixture: create real
recorded results first, remove only the completed Run's coordination row, then
exercise search/get/history/output reads. It does not shut down PostgreSQL, put
raw SQL in an SDK journey, or pretend a selective-row fixture already exists.
Failure injection stays with existing server/Oracle controls;
`hold_publications` is correctly excluded as an unrelated Artifact fixture.
Adapter journeys exercise the shared owner without duplicating every predicate
case on every surface.

Runner ownership now distinguishes inline `wyrd-server` tests (`test:wyrd` owner
with exact focused lib selectors) from explicit integration targets. Existing
Rust journey, server/Oracle, MCP, CLI, schema and served-OpenAPI owners are named;
new exact test selectors are recorded only after the tests exist. Performance
evidence is scoped to representative plans/resources and the existing conditional
hot-path benchmark policy, without a new benchmark subsystem or throughput claim.

## Bounded corrections made during validation

Two transcription inconsistencies were reported to the author and independently
checked after correction:

1. The runner table had associated inline query/outbox tests with an integration-
   target-only lane; it now names the actual inline owner and restricts that lane
   to integration targets it selects.
2. The design supplement's duplicate concrete schema omitted the three new
   fields although its prose/table included them; the schema block now agrees
   with revision 7.

Neither correction adds behavior, changes a finding identity or reopens discovery.
No unresolved artifact-scope inconsistency remains from this check.

## Preserved history and limits

FIND-TASK-003-1 through FIND-TASK-003-9 remain unchanged and unclosed. The sole
original acceptance matrix remains in the first verdict; it is not duplicated or
represented as revision-7 proof. TDD remains **VIOLATED** for original scenarios
2–4 and parts of 5. New remediation follows test-first execution without inventing
historical RED evidence.

HEAD remained the candidate. I checked the contract/design diff and final bounded
corrections; no production/test source, migration, generated artifact or warehouse
was modified. No runtime test, benchmark or fault reproduction was run during this
artifact check. The revised packet describes required work and proof, not an
implemented or experimentally verified correction.
