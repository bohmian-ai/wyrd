# UIPERF-UNOWNED r3 finding validation

Subject: base 8d670d3c1; candidate
bc8c0d1a99cc544b947b904b0ab1e3d7c706d629. The reviewed range is the
two-endpoint diff `git diff 8d670d3c1 bc8c0d1a9`. HEAD remained unchanged.
The approved contract is SPEC-wyrd-ui-refresh revision 6. The closure baseline
is the r2 verdict, validation and UIPERF-UNOWNED-R2-finish-bounded-detail-proof.md.
Only FIND-UIPERF-UNOWNED-1, -4, -6 and -7 are assigned. FIND-3 and FIND-5 remain
closed; FIND-2, UNOWNED-11 and Verify labels remain with UIPERF-VERIFY.

Authority applied: current maintainer instructions; AGENTS.md contract ownership,
client/server and Testing rules; the explicitly requested read-budget rule in
the maintainer worktree AGENTS.md:203-211; implementation-plan.md:392-402 hard
rule 2; architecture/wyrd-design.md Card lookup/Related Cards; SQL tenant rules
and architecture/wyrd-security-posture.md tenant binding. The candidate's own
AGENTS.md lacks the newer read-budget paragraph; the current instruction
explicitly applies it. The candidate-added architecture paragraph is reviewed
implementation, not independent approval to retain an unbounded contract.

## Closure decisions

- FIND-1: REVISED, remains open. The opt-in UI path is bounded, but the ordinary
  root read and Model/Data roots remain unbounded. The new option creates a
  separate HTTP/MCP read contract that bypasses the SDK owner. Required
  changed-read statement and plan proof is also incomplete.
- FIND-4: CONFIRMED CLOSED. Repository-policy measurement is now supplied with
  the existing GitHub mock, comparable fixtures, warm-up, five samples, HTTP
  counts, derived Card-statement provenance, waves and measured medians.
- FIND-6: CONFIRMED CLOSED. Independent overview reads now start after the root
  succeeds while version history is pending. The deferred-executor test pins
  this ordering and preserves the denied/missing-root gate.
- FIND-7: CONFIRMED CLOSED on available recorded evidence. Both Python tasks
  are recorded as exit 0 at 259525da1. No Python, public Python projection,
  dependency or production change occurs between that commit and the candidate.
  The supplied final checks log does not independently show those Python runs;
  this limit does not invalidate the unchanged candidate-bound carry-forward.

## FIND-UIPERF-UNOWNED-1 — The root read remains unbounded behind an opt-in contract

Classification: INCORRECT, with contract VIOLATION and associated EVIDENCE_GAP.
Validation: CONFIRMED for the existing bounded-root requirement; correction
scope revised to the maintainer's current all-caller/read-budget ruling.

Requirement: original UNOWNED-2 and prior FIND-1 require bounded relationship
reads and payloads; implementation-plan.md hard rule 2 rejects per-row and
unnecessary reads; current instructions explicitly require judging the flag
against a bounded shared root and paged related owner. Contracts belong in
wyrd-spec and are projected through first-class SDKs. Lists are bounded and
paged; changed reads require statement capture at two sizes and a large-table
EXPLAIN proving the intended indexed plan without a sort/full scan.

Locations and actual path:

- components/cards/routes.rs:160-173, 869-906 defines private CardReadQuery
  with omit_inbound default false. src/mcp/cards.rs:50-90 defines its own flag.
- components/cards/service.rs:156-175 calls inbound_relationships unless the
  caller selects omission. The ordinary UID owner at service.rs:114-130 also
  hydrates all inbound edges.
- wyrd-sql/src/queries/cards/relationships.rs:114-129 orders and fetches every
  matching source with no limit or cursor.
- wyrd-ui/packages/ui/src/lib/cards.ts:159-163 explicitly keeps full inbound
  hydration for Model and Data. src/lib/subject-host.ts:38-43 consumes that
  full graph for Verifier names and Data baseline filtering.
- packages/ui/src/lib/node.ts:54-63 uses raw GET for the option because the
  SDK cannot express it. wyrd-client/src/cards/reads/get.rs:40-95 continues
  sending the ordinary exact/UID routes; the Rust/Python/TypeScript SDK
  projections do not gain the new option. No corresponding wyrd-spec request
  change is present in this remediation diff.

Starting conditions and trigger: a supported Model/Data Card has more than
1000 referring Verifiers, or an SDK caller reads a highly connected Prompt.
Opening the Model/Data detail or performing an ordinary SDK get still reads,
sorts, hydrates and transfers all reverse edges before the bounded related
page. The unbounded query is selected intentionally, not merely reachable by
an exotic input. The new 1001-Agent browser test itself demonstrates that a
default Prompt root returns 1001 inbound refs.

Expected: the common root stays bounded for supported callers; reverse edges
are reached through the existing paged related owner. Actual: selected UI kinds
opt into an alternate result shape while ordinary clients and the Model/Data
page keep degree-dependent root work. The flag improves the measured Prompt
path but does not close the common cause. No measurement demonstrates that
the conventional bounded-root target worsens latency.

The associated proof gap is concrete. The new server test at
pg_card_declaration_route.rs:6024 uses one Agent and checks semantic omission,
metadata/spec/status preservation, outbound preservation and UID refusal; it
does not capture SQL. The browser test at ui-pages.integration.test.ts:1665
checks 1001 refs, 21 pages, one flagged root, cursor progression and constant
total Card HTTP counts across those pages, but does not pin that total to an
explicit numeric budget or capture root SQL at two cardinalities. The related
SQL tests in lookup.rs:792-832 and 1007-1050 genuinely capture one statement
and bounded rows at 0/1/50/51 and over 1001 sources. They are valid shared-owner
proof and need no duplicated paging matrix in every SDK. They do not prove the
enclosing root read. The only relevant EXPLAIN test, lookup.rs:1068-1111,
explains lookup_statement, not related_cards or the changed root path; it
checks Card indexes and absence of a Card Seq Scan, not absence of a sort.
Index existence alone cannot establish the mandatory plan property. This is
missing required proof, not a source-only claim that a measured full scan occurs.

Smallest correction: remove the special omit_inbound branch and make the
existing server root owner bounded for every caller, serving inbound expansion
only through cards.related. Reuse existing contracts/projections and update
the candidate-added documentation at its owner. Adapt the existing Model/Data
baseline consumer so it preserves correct evidence without restoring an
unbounded root or eagerly draining all related pages during page load. Preserve
exact identity, files, spec/status, denial/absence, permissions and audit.
The present maintainer ruling supersedes the earlier remediation task's
instruction to preserve ordinary full-read mechanics; this is settled scope,
not a request to invent semantics or a SPEC_REVISION_REQUIRED ambiguity.

Pin explicit HTTP/SQL/wave budgets, root statement counts at two meaningful
cardinalities and the actual related/root plan at large size. Keep existing
continuation and no-per-row assertions. Prove changed public semantics through
focused real SDK journeys, reusing shared SQL coverage once. No cache,
materialized view, framework, benchmark or synthetic host load is justified.

## Measurement, overlap and execution assessment

The task's r2 table measures ea8f60ea1, f6d660ef2 and 259525da1. Comparing
259525da1 with bc8c0d1a9 shows only task evidence, a TypeScript annotation in
the overlap test and a UsedBy test filter distinguishing its related request
from Relationships. Production is identical, so those measurements carry to
this candidate. The named commits exist. The raw five-sample medians agree
with the table, including Repository non-selected 191.3 / 143.8 / 146.8 ms
and selected 162.8 / 143.1 / 152.9 ms. The table records the extra Relationships
call honestly, rather than claiming fewer HTTP requests for r2.

Repository's six Card statements remain consistent: loadRepositoryPolicy at
repositories.ts:235 calls cards.get_by_ref directly without omit_inbound,
then overlaps version listing and connection reads. It does not use readCard's
five-statement flagged path. Removing the selected-version read is the prior
conventional fix; the newly supplied data adequately closes FIND-4. Statement
numbers are explicitly derived Card-data statements, not captured totals for
authentication, transaction control or all page operations. The scratch
measurement harness being removed is not itself a defect.

For FIND-6, detail/+page.server.ts:69-82 starts the header and awaits the shared
root, then starts the overview panels alongside the still-pending heading.
ui-pages.test.ts:535-568 holds cards.list, asserts both related reads started,
then releases it; denied and missing roots issue only cards.get_by_ref and no
panels. The existing Verifier/Agent/request pins remain. The task reports
5 -> 4 measured waves and lower medians on Prompt/Verifier/Agent. This is
adequate dependency-order proof; no wall-clock threshold is needed in a unit
test. It does not claim that version enumeration itself has been redesigned.

The supplied checks log ends `exit 0`, includes workspace and server Clippy,
TypeScript/UI checks (172 tests passed) and codegen parity. The task separately
records focused server, MCP, SQL and browser journeys and Python lint/type
passes. Those runtime assertions were inspected; they were not independently
re-executed here. The orchestration environment could not connect to the Docker
socket, preventing repository-Postgres reruns. Passing codegen cannot prove
parity for a request option never owned by wyrd-spec or exposed by an SDK.

## Invariants and carried-forward coverage

This diff adds no SQL statement or migration. The existing related read uses
TenantConn and applies root/result/nested visibility before projection. It
returns at most 51 rows before wire truncation to 50 with continuation. The
index/tenant sources remain:

- 20260601000018_card_relationships.sql:20-26 tenant-qualified foreign keys,
  :39-46 forced RLS, :48-49 card_relationships_target_idx;
- 20261024000000_flat_card_identity.sql:16-18 cards_identity_unique and
  :35-45 relationship unique key with tenant/Card prefix for outbound edges;
- 20260601000014_card_declaration_operations.sql:85 Card UID uniqueness;
- 20261111000002_repository_cards.sql:31-33 cards_one_selected_version.

All migrations are under crates/wyrd/wyrd-sql/migrations. These indexes support
the intended joins; the mandatory large-plan proof remains part of FIND-1.
The changed shared routes keep authorization, absence concealment, UID checking
and nonblocking audit staging. Hosted evidence explicitly retains full-read
behavior, so omission does not silently change its current files/status input.
Changed fallible Rust items document Errors and return WyrdError. No additional
correctness, tenancy, audit, durability or journey regression is retained.
Closed visibility/MCP-negative findings retain their assertions. No excluded
Verify-label work is reopened. The remaining blocker is the incomplete common
root correction and its mandatory proof, not an expanding list of new issues.
