# UIPERF-UNOWNED r2 finding validation

## Subject and scope

Base: a749d7b571dd830fde0ff65a31e956c5dd9c0e4d.
Candidate: f6d660ef23f6b7adf23f892394db78e2e770d0d3, detached and unchanged.
Read the cumulative two-endpoint diff, then isolate the task changes through
f4df7d8856442cfb8f92e0d26f520cea6aa6fa19,
50d501c8968a2463ff6a1c197e8c421bbfc6eecd, and f6d660ef2. Changes brought
by merge 28f5adf2f are context, not independently assigned remediation.

The original task and r1 verdict, findings-validation and remediation packet
remain the closure baseline. The maintainer's 2026-11-26 revision-6 ruling
supersedes the candidate's revision-5 scope: FIND-UIPERF-UNOWNED-2,
UNOWNED-11 and the Verify-label portion of UNOWNED-16 belong to UIPERF-VERIFY.
UNOWNED-6's Repository-policy count projection is expressly added here.
The revision-6 spec on change/wyrd-ui-refresh records that reassignment;
the candidate spec header itself remains revision 5. No source was edited.

## Prior closure and proof assessment

- FIND-UIPERF-UNOWNED-1: REVISED, incomplete closure. The new related page is
  bounded, but the enclosing page still hydrates every root inbound edge.
- FIND-UIPERF-UNOWNED-3: CONFIRMED CLOSED on the assigned lookup/related
  surfaces. Root, result and nested-source visibility predicates precede
  construction. Existing exact-read behavior is not reopened as a new
  security finding here.
- FIND-UIPERF-UNOWNED-4: original missing related/Agent/Account measurements
  are supplied. Mandatory measurement coverage remains incomplete for the
  human-added Repository-policy scope, as described below; this is a scope
  addition, not a claim that r1 demanded that measurement already.
- FIND-UIPERF-UNOWNED-5: CONFIRMED CLOSED. MCP github journey now checks
  the exact lookup-limit code, no-Card-read denial and scoped UID omission;
  related has positive and scoped/denied calls too.
- UNOWNED-6 Repository policy: production correction and request pin PASS;
  latency evidence FAIL. Repository status carries selected_bindings and
  loadRepositoryPolicy no longer reads the selected Card separately.
- Excluded Verify labels: no new label lookup is introduced by the three
  task commits. The pre-existing verifierLabels helper is unchanged.

The real Rust, Python, TypeScript and MCP journeys exercise related reads,
scope refusal/omission and returned stored specs; the UI browser journey
exercises 50 rows, cursor continuation to row 51 and Back through the real
TS client/server/Postgres path. SQL tests cover 0/1/50/51 and 1001 relations,
duplicate edges, exact pins, hidden/missing roots and bounded nested sources.
Shared paging machinery need not be retested exhaustively in each language;
each shipped surface has actual journey calls and negative behavior.

The statement-count regression executes the production SQL owner and captures
one statement per page. HTTP tests assert one related request with the returned
cursor and no lookup. The derived Card statement counts in the measurement
table are acceptable when identified as derived: baseline 51 x 6 = 306,
candidate 6 + 1 = 7. They are Card data statements, not captured totals for
authentication, transaction control or other page work. The raw five-sample
medians agree with the published numbers. The removed scratch measurement
file is not itself a defect and no benchmark is required.

## FIND-UIPERF-UNOWNED-1 — Root relationship hydration remains unbounded

Classification: INCORRECT. Validation: CONFIRMED, independently source-checked.
This retains the existing r1 finding and narrows the remaining correction.

Authority: r1 FIND-1 explicitly identifies the unbounded root relationship
payload; its remediation requires bounding relationships and projected
payload. Original UNOWNED-2 and implementation-plan.md hard rule 2 require
bounded per-page reads. New cards.related paging alone does not establish
that the page containing it is bounded.

Locations: UI detail/+page.server.ts:66-68 under
crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/cards;
packages/ui/src/lib/loaders.ts:246-250 and cards.ts:155-158;
crates/wyrd/wyrd-server/src/components/cards/service.rs:167-173;
crates/wyrd/wyrd-sql/src/queries/cards/relationships.rs:118-129.

Starting state and trigger: open a Prompt with more than 1000 referring Agents
or a Verifier with similarly high inbound degree. Before the related page
loads, CardHeader requests cards.get_by_ref. get_card_objects_by_ref calls
inbound_relationships, whose unbounded SELECT/fetch_all returns every source;
hydration puts them into the root Card envelope. A 50-row related page therefore
still follows an unbounded root payload and database result.

Expected: a bounded root/header projection for the affected page plus the
bounded related continuation. Actual: the related query is bounded, while the
root still grows with total degree. The 1001-edge SQL regression invokes
related_cards directly, so it cannot detect this enclosing-path failure.

Smallest correction: reuse the registry projection owner to avoid full
reverse-edge hydration on this UI root path, preserving exact Card/status,
visibility and required behavior of other full-read consumers. Add a focused
real detail-page journey with more than 1000 edges that asserts bounded root
and related payloads, continuation and constant per-page requests/statements.
Do not raise limits, introduce caches or silently lose reachable rows.

## FIND-UIPERF-UNOWNED-4 — Added Repository-policy measurement is missing

Classification: EVIDENCE_GAP. Validation: CONFIRMED for the newly assigned
UNOWNED-6 Repository-policy scope; original r1 measurement omissions are closed.

Authority: the maintainer requires a before/after table with measured median
latency for this performance remediation and explicitly adds Repository policy.
Implementation-plan.md hard rule 2 requires performance proof for touched
routes. This preserves the mandatory evidence boundary rather than asserting
that removing the read is incorrect.

Location: changes/active/wyrd-ui-refresh/tasks/UIPERF-UNOWNED.md:210.
Starting state and trigger: view a non-selected Repository version while the
family has a selected version with bindings. The conventional status
projection correctly removes the second exact Card read, and unit/SDK/UI
assertions protect counts and selected-binding truthfulness. The table gives
12 -> 6 Card statements but explicitly says latency is not measured because
the GitHub App mock is needed and the removed read was concurrent.

Expected proof: comparable before/after Repository-policy medians, HTTP and
statement provenance, and waves under the existing GitHub mock journey.
Actual proof: request/statement reduction is pinned, but no latency sample
covers this newly assigned path. Concurrency does not establish latency.

Smallest correction: supply that focused functional measurement and update
the task evidence. No production change is required solely for this gap.

## FIND-UIPERF-UNOWNED-6 — Related reads wait on independent version history

Classification: INCORRECT. Validation: REVISED/CONFIRMED by a separate focused
source check; the defect is host scheduling, not the repeated root await.

Authority: implementation-plan.md hard rule 2 requires independent reads to
run concurrently; the current request explicitly asks whether five waves
are minimal. No measured dispute establishes that overlap worsens latency.

Locations: UI detail/+page.server.ts:66,83-86,97-103;
packages/ui/src/lib/loaders.ts:246-251. These paths are under the UI root
identified above. Task evidence lines 206-208 records five waves unchanged.

Starting state and trigger: load the Prompt UsedBy, Verifier RunsOn or Agent
Prompts overview while version-list work is outstanding. CardHeader awaits
the exact root, then listVersions. The host awaits the entire header before
starting the known cards.related request. Neither related input nor its
authorization depends on the version-list result. On a successful root read,
this imposes a preventable versions -> related dependency on page completion.

The standalone loadUsedBy/readVerifier root check is not itself an extra
host HTTP wave: readCard shares the already-settled root in the same context.
Preserve the existing denied/missing-root gate and its no-dependent-request
assertion in ui-pages.test.ts. This finding does not reopen separately assigned
version enumeration or require launching related before root authorization.

Smallest correction: after the exact root succeeds, overlap the independent
version/header and related-panel work through existing context and Promise.all
machinery. Pin that related starts while a version response is deferred,
preserve one related request per page and refusal behavior, then update the
focused wave/latency measurements. No new framework is justified.

## FIND-UIPERF-UNOWNED-7 — Required Python gate passes are not evidenced

Classification: EVIDENCE_GAP. Validation: CONFIRMED by independent inspection
of the original task and supplied checks log.

Authority: the current request explicitly requires py:lints and py:typecheck
passes because three branches stack on this candidate. Python AGENTS.md's
public API six-layer rule requires authored stubs to pass those checks.
mise.toml:1077-1087 defines Ruff plus check_stubs and ty check respectively.

Starting state and trigger: accept the changed Python related-read wrapper,
exports and authored stubs for downstream stacked work. Expected proof: both
candidate-bound tasks pass. The supplied checks log and task contain no such
results. Rust clippy, codegen and Python runtime journeys do not establish them.

Review attempts reached environment failures before checking source: the
default uv cache is read-only; a writable UV_CACHE_DIR retry gets past that
but dependency sync fails on denied DNS/network while downloading packages.
These failures establish neither a lint/type failure nor a pass.

Smallest correction: run mise run py:lints and mise run py:typecheck in the
prepared environment and record candidate-bound passing output, correcting
only actual diagnosed failures. No production change follows from this gap
alone; sandbox limitations do not convert absent mandatory proof into a pass.

## SQL, contracts and execution limits

The related production query takes TenantConn; forced RLS and tenant-qualified
relationship foreign keys are established by
20260601000018_card_relationships.sql:20-26,39-46. Exact roots use
cards_identity_unique from 20261024000000_flat_card_identity.sql:16-18;
reverse traversal uses card_relationships_target_idx from
20260601000018_card_relationships.sql:48-49; outbound traversal uses the
tenant/Card prefix of the relationship unique constraint from
20261024000000_flat_card_identity.sql:35-45. Card UID uniqueness is in
20260601000014_card_declaration_operations.sql:85. The selected-version join
uses cards_one_selected_version from 20261111000002_repository_cards.sql:31-33.
All migration paths are under crates/wyrd/wyrd-sql/migrations/.

The related statement applies root/result/nested visibility, fetches at most
51 rows and at most 51 nested refs before wire truncation to 50 with
more_inbound. Cursor comparison and ordering use the same kind/name/version/UID
tuple. This prevents earlier-row replay on continuation; no snapshot guarantee
against concurrent additions is claimed. The new query does not introduce a
tenant bypass, durable write, cache, materialized view or framework. MCP reuses
the existing Card authorization and nonblocking audit staging. Contracts live
in wyrd-spec with thin SDK projections; new fallible Rust operations document
errors and use WyrdError. No new correctness/audit/durability defect is retained.

The supplied checks log ends exit 0 and covers workspace/server Clippy,
TypeScript/UI and codegen checks, including 171 passing UI tests. Focused SQL,
SDK, MCP and UI journey results are recorded by the implementer in the task;
their assertions were inspected. Docker socket access prevents independent
Postgres/journey repetition in this review environment. Python limits are
separately retained above. No benchmark, source/test edit, commit or push ran.
