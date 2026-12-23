# TASK-002 UI performance remediation validation

Recommendation: FIX_REQUIRED.

Base: ca8ea8fcf395a95bdfe253867fec4cbf179c5b93.
Candidate: 15aa522e8666615c9fd6ea88b269574940a3487a.
Comparison: git diff ca8ea8fcf 15aa522e8.
Approved contract: changes/active/wyrd-ui-refresh/spec.md, revision 6;
TASK-002 originally names revision 2 and REQ-001, REQ-005 and REQ-030.
The current approved requirements and implementation-plan.md hard rule 2 govern.

This is a focused remediation review of UIPERF-002-1 through UIPERF-002-6,
their consumers and the merged cards.lookup dependency. Earlier task acceptance
evidence is carried forward only for unchanged behavior. No task-wide visual or
unrelated Verify discovery review was restarted. No source or tests were edited.

Path abbreviations: UI = crates/wyrd/wyrd-server/wyrd-ui;
SQL = crates/wyrd/wyrd-sql; SERVER = crates/wyrd/wyrd-server/src.

## Prior finding closure

### UIPERF-002-1 — NOT CLOSED

The original all-Service root join is gone, but the implementation changes the
answer rather than preserving its approved population. See FIND-TASK-002-8.
UI/packages/ui/src/lib/observe.ts:1313-1316 deduplicates all range spans into
Service keys and marks roots, SERVER and CONSUMER spans as entries. At 1343-1345,
only selected entry durations enter p95. Unselected groups still exist, but no
root join remains. The new physical-plan assertion at
UI/src/lib/ui-library.integration.test.ts:961-968 checks no Join and the presence
of AggregateExec; this cannot prove the root-based statistics that were required.
The entry-span test deliberately proves different statistics.

The smallest correction remains at overviewQueries' Service-statistics owner:
preserve child-Service membership selecting owning roots, deduplicate root
identities, restrict the selected membership before the costly join/aggregate,
and retain cheap range-wide choices. No cache or approximate percentile is needed.

### UIPERF-002-2 — PARTIAL; DISPUTE NOT ESTABLISHED

UI/packages/ui/src/lib/observe.ts:1334-1355 and loadObserveOverview still generate
five concurrent telemetry operations, including three spans statements. The
component test at UI/src/lib/ui-pages.test.ts:2027-2037 explicitly expects five;
the real-source Service test at ui-library.integration.test.ts:957-961 does too.
They do not assert the audit's three-operation target.

All three copied trend definitions now share identical SQL and parameters
(observe.ts:1327-1334). The real-source test at
ui-library.integration.test.ts:705-714 executes that dataset once and compares
its measure-bearing rows to the page charts; the save test checks identical
query JSON. These are useful producer/result assertions. The existing Overview
journey at UI/src/lib/ui-pages.integration.test.ts:862-889 persists and executes
the copy, asserting populated panels and count 9, but does not assert the actual
analytical statement count. A generic dashboard journey already asserts a
bifrostReadDecisionCount delta of one for duplicate panels at lines 5366/5374;
TASK-002-observe.md:313 records that journey as not run because of a layout
failure. Either execute that existing shared-owner proof together with the
identical-input assertions, or add the narrow read-decision delta around the
existing Overview copy execution. No additional executor test framework is needed.

The numeric comparison at TASK-002-observe.md:310 is preliminary measurement,
not proof that the current target worsens latency for the same approved
population. See FIND-TASK-002-9. Either make the conventional combined read meet
the target with actual plan reuse, or supply an attributable same-workload
measurement supporting the exception. Reuse the existing dashboard executor and
pin one executed statement for the three saved panels; no execution framework.

### UIPERF-002-3 — PARTIAL; DISPUTE NOT ESTABLISHED

overviewBucket at observe.ts:1233-1238 widens arbitrary long ranges. A maximum
of 31 occupied aligned buckets is credible (30 intervals can overlap one extra
boundary bucket). ui-library.integration.test.ts:864-914 checks a 400-day range,
20 displayed series, exact total counts and the folded tail; the save test
checks portable bucket bindings. These address the range-width defect.

The SQL at observe.ts:1337-1338 still emits every environment/bucket and computes
both percentiles for environment groups as well as pooled groups. The portable
dataset at 1329-1330 also groups all environments; CASE on the aggregate output
does not eliminate the aggregate's per-environment state. foldSeries at
1373-1394 reduces rows only after receiving them. The test checks the loader's
folded result, not a fixed SQL result bound. Thus the upstream cardinality and
discarded exact-aggregate work remain. TASK-002-observe.md:315 admits that SQL
rows remain proportional to environment count.

The fold timing range at task line 314 is preliminary evidence; the sound
dispute is not established for the reasons in FIND-TASK-002-9. Preserve exact
pooled percentiles and counts, and either rank/fold the environment tail in the
existing SQL owner with a fixed returned-row bound, including portable queries,
or provide the measured exception the maintainer permits. No materialized view,
cache or new query framework is required.

### UIPERF-002-4 — INDEX CORRECTION PRESENT

The concatenation predicate is replaced by paired identity comparisons and
bound unnest arrays in SQL/src/query/compile.rs:142-208 and
queries/cards/field_resolver.rs:64-68. Migration
SQL/migrations/20261126120000_cards_listing_identity.sql defines
idx_cards_listing_identity on (data_tenant_id, kind, name, version), with
status <> 'deleted', matching the existing listing lifecycle scope. The
50,000-row EXPLAIN test at queries/cards/list.rs:438-510 checks each cards read
uses that index and returns the three requested identities. Operator tests pin
Eq/Ne/In/NotIn and reject a pattern operator.

Overview's intended new consumer instead uses the merged cards.lookup owner.
That owner accepts TenantConn, binds identity arrays, has a 1000-entry contract
bound (above Overview's 600 maximum), omits inbound work by default, and probes
cards_identity_unique. Its defining migration is
SQL/migrations/20261024000000_flat_card_identity.sql:16-18, whose live predicate
matches lookup's status NOT IN ('deleted', 'failed', 'expired'). Forced RLS is
defined by SQL/migrations/20260601000006_cards.sql:104-111. The inherited lookup
EXPLAIN test at queries/cards/lookup.rs:1085-1128 uses 20,000 Cards and 600 refs,
rejects a cards sequential scan, and asserts identity and UID indexes.

No new tenant escape or unbounded history scan was found in these production
paths. Runtime closure remains subject to the failing UI gate below; a passing
historical list plan is not evidence that the merged Overview currently runs.

### UIPERF-002-5 — NOT CLOSED

The loader intends one exact-ref cards.lookup after telemetry, with no list
pagination or filter-byte fan-out (observe.ts:1459-1464). The merged dependency
provides the wire operation, node executor case and server route, but not the
UI helper it imports. FIND-TASK-002-7 prevents this path from building.

The new real-source scale test asserts executor batches [5, 1] and the
cards.lookup operation for 202 listed versions (ui-library.integration.test.ts:
849-852); component tests check a populated/crowded fixture and an empty fixture
with no Card operation. These assert intended operations, not actual HTTP and
SQL counts over 0, 1, 202 and 600 distinct long-name identities. At the shared
SQL owner, lookup_reads_refs_and_uids_in_one_statement asserts one captured
statement at lookup.rs:723-726, but later calls discard the captured counts;
the 600-ref test is EXPLAIN, not a second-size statement-count assertion.
The repository's required two-size count protection is therefore incomplete.

Restore the existing bounded lookup flow, then pin the counts at the cheapest
owning boundaries: SQL StatementCapture at small and large input sizes and
Overview transport counts across its required visible populations. Reuse
existing fixtures and runners. Description absence or refusal must continue to
leave working telemetry available. Do not add a lookup per row.

### UIPERF-002-6 — IMPLEMENTATION PRESENT; EVIDENCE_GAP

UI/src/routes/t/[tenantKey]/observe/overview/+page.server.ts:18 registers
wyrd:overview; +page@[tenantKey].svelte:214 invalidates that dependency. This is
the conventional scoped fix. The component test at
UI/src/lib/ui-pages.test.ts:2113-2138 mocks invalidate and manually reruns the
page load, asserting the dependency and no invalidateAll. It does not run
SvelteKit's navigation/layout invalidation or count the session/principal
requests. TASK-002-observe.md:325 explicitly acknowledges that required proof
is missing. The minor classification is preserved; it is not a new production
bug claim. Close it through the existing browser/transport test boundary,
counting zero unrelated shell requests on Try again, without a recovery or
fault-injection framework. A controlled transport failure is sufficient.

## New findings independently checked against source

### FIND-TASK-002-7 — REGRESSION — Merged UI cannot build

Disposition: CONFIRMED by a separate focused source check.

Authority: REQ-005, REQ-030; wyrd-ui skill Verification; mandatory ui:check.
Location: UI/packages/ui/src/lib/observe.ts:10 and 1462;
UI/packages/ui/src/lib/cards.ts has no lookupCards declaration/export.

Starting condition/trigger: build the UI or load any module importing observe.ts
on candidate 15aa522e8. Expected: the merged exact-ref description hydration is
available and the UI builds. Actual: the requested export does not exist.
The supplied review-uiperf-002-r1-checks.log ends with exit 1 and
MISSING_EXPORT: lookupCards is not exported by src/lib/cards.ts. Direct reading
of the committed candidate confirms the same missing symbol. The merge supplies
cards.lookup transport/server support but does not close this consumer seam.
This blocks the UI, not only optional descriptions.

Smallest correction: complete/reuse bounded exact-ref lookup at the existing
cards.ts owner and route Overview through it, preserving empty-input skip,
missing/refused description behavior and the existing batch bound. Re-run
ui:check and focused Overview assertions on the corrected integrated candidate.

Related mandatory verification gap: schemas.ts changed to export exactVersion,
but task evidence line 410 says codegen:check was not run. The UI skill explicitly
requires that check when schemas.ts is touched. Supply the valid check result;
no generated/source change is requested unless the check exposes drift.

### FIND-TASK-002-8 — REGRESSION — Service figures use a different population

Disposition: CONFIRMED by a separate focused source check.

Authority: spec REQ-005 at lines 132-143; UIPERF-002-1's explicit preservation of
matching-child to owning-root semantics. Location: observe.ts:1313-1316 and
1343-1345; changed assertions at ui-library.integration.test.ts:716-722 and
946-951; changed population note in the Overview page.

Starting condition/trigger: a child Service sends a successful short SERVER
span in a trace whose owning root is slower or failed; open Overview or select
that child. Expected: request summaries, errors and latency use the selected
deduplicated root population. Actual: Service activity uses the child's entry
span count/error/duration while the totals use roots. The candidate's test
asserts inventory errors 0/p95 20 ms although its owning roots have errors 1 and
100 ms latency. The selected-child test asserts p95 87 ms while the selected
roots are 200 ms. Multiple nested SERVER entries can also inflate the count.
The user is shown incompatible request figures within one investigation.

Task evidence calls this a ruling and explicitly leaves REQ-005 wording to the
spec owner. No overriding approval is present in the supplied request, approved
spec, implementation-plan or finalized design. An implementation record cannot
change the approved population. This is settled approved behavior, not a request
to invent new semantics or revise the spec.

Smallest correction: restore the root-based Service statistics at overviewQueries,
optimize the selected population there, and restore tests and presentation to
that contract. Use unequal root/child durations and failure states, including
multiple nested entries, to protect identity counting and exact root percentiles.

### FIND-TASK-002-9 — EVIDENCE_GAP — Timing table does not describe the candidate

Disposition: CONFIRMED for the table mismatch; dispute assessment REVISED by a
separate focused source check to avoid rejecting measurements merely because
the harness was uncommitted or because it used debug builds.

Authority: the current review request's mandatory credible before/after table
and measured-dispute rule; implementation-plan hard rule 2.
Location: TASK-002-observe.md:310, 314, 354-387, 411.

Starting condition/trigger: use the table to accept this remediation or its
exceptions. Expected: attributed same-workload measurements and HTTP/domain
statement/wave counts consistent with the reviewed implementation and tests.
Actual: the no-selection after row at line 361 still says five telemetry plus
three Card SELECTs, while source intends one cards.lookup and tests assert
[5, 1]. Line 377 calls the Card wave identical before/after; line 387 separately
says three lists became one lookup with latency not measured. The current
candidate cannot build. These records do not establish a current full-load
after median. Other interaction medians are expressly not measured.

The combined-read and SQL-fold disputes give numeric preliminary results
(235.5 versus 69.0 ms; 95-160 versus 65 ms) but do not identify the tested
alternative SQL/commit, workload/cardinality, or run/median protocol sufficiently
to establish same-population comparisons for their exceptions. The release
table does not repair that omission. This does not assert the numbers are false
or that combining is necessarily faster. Deleting a temporary timing harness is
not itself a defect, and a permanent benchmark framework is not required.

Smallest correction: after the build/population correction, attribute the
before/after subjects, seed/range/cardinality and run protocol; record current
request, domain SQL/Bifrost and wave counts with measured medians. For retained
exceptions, identify the compared SQL and equivalent population and provide the
same-workload measured comparison. Otherwise apply the conventional target.
Distinguish domain SELECTs from transaction/tenant/setup commands and avoid
counting executor batches as HTTP requests.

## Other affected invariants and verification limits

The read changes stay at existing owners: no cache, materialized view, new
framework or durable state was introduced. The shared query compiler's new
fallible helper returns WyrdError and has rustdoc with Errors; its new enum
variant/fields and changed tests have documentation. Card wire contracts remain
owned by wyrd-spec, with the merged lookup contract there. PostgreSQL paths use
TenantConn/forced RLS; Bifrost range predicates are bound timestamps and queries
remain under the authenticated Oracle tenant context. Existing hourly telemetry
partitioning and Service/trace Bloom declarations apply; no environment/kind
index or sort guarantee is invented. Save remains one existing analytics write;
malformed-range validation precedes reads; section failures remain isolated in
the loader. No changed audit or durability mechanism was found.

Candidate assertions were inspected, not re-executed. The available check log is
a real failing UI build and agrees with committed source. Historical pass claims
in task evidence cannot override it. No Docker/pnpm/mise denial was observed in
this review, and no successful candidate-bound runtime run is claimed. The
unchanged source was confirmed at HEAD 15aa522e8666615c9fd6ea88b269574940a3487a.
