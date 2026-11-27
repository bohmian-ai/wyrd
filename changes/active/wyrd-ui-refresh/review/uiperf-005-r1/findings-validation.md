# TASK-005 focused remediation validation

Subject: base `c76e32a839ecbeb143a008643963148abf5ad9a8`, candidate
`a4504099ea84a5847f8fee5ceaca6156fd41e449`. Approved specification:
`changes/active/wyrd-ui-refresh/spec.md`, revision 5. The direct two-commit
range was inspected; the candidate remained immutable. Prior task findings
FIND-TASK-005-1 through FIND-TASK-005-8 remain closed under the source-backed
TASK-005-r2 record. This review does not restart that acceptance audit or reopen
TASK-010 cache behavior.

The retained findings below received separate independent source validation.
The SQL boundary review covered persistent pricing, tenancy, indexes, contracts,
and permission/audit handling. UI validation covered the actual loaders,
components, request assertions, browser assertions, and changed Gateway journey
consumers. No source or tests were edited; no benchmark was run.

## Retained findings

### FIND-TASK-005-9 — INCORRECT — Pricing still traverses retained history to enumerate models

Disposition: CONFIRMED. Prior closure source: UIPERF-005-3.

Authority: implementation-plan.md maintainer hard rule 2; performance audit
TASK-005.md, UIPERF-005-3, bounded ordered listing projections and retained-history
work. REQ-019 preserves historical prices while allowing current price inspection.

Location: `crates/wyrd/wyrd-sql/src/queries/gateway.rs:337-341`,
`PRICING_VIEW_SQL`; consumer
`crates/wyrd/wyrd-server/src/components/gateway/service/views.rs:302`.

Starting state and trigger: a tenant retains many inactive versions of one model,
including a model no deployment currently lists, and opens Pricing. The pricing
side of the listing runs `SELECT DISTINCT p.deployment, p.model` over the version
table, ordered by that pair with `LIMIT $3`. It must inspect/deduplicate the
versions belonging to each distinct address before finishing that address or
finding its successor. With one address it traverses all its retained history
even though it returns one address. The output limit bounds distinct addresses,
not the version entries examined.

The existing primary key and effective-time unique key in migration
`20260924000000_gateway_administration.sql:126-127` provide ordered version
entries. They do not provide one index entry per distinct model. The new partial
active index in `20261125005100_gateway_active_pricing.sql` protects in-force
lookups, but cannot cover this unfiltered history enumeration. Tenant isolation
is present; the defect is retained-history work on an ordinary page load.

`gateway_views_and_section_writes_cost_fixed_statements` asserts one statement,
200-row output, ordering and continuation with 1000 retained versions. Those are
useful assertions, but neither statement count nor returned row count bounds the
entries consumed inside DISTINCT. Consequently the statement-count evidence does
not close this remaining part of UIPERF-005-3.

Smallest correction: change the existing SQL listing owner to obtain successive
distinct model addresses through bounded index seeks, preserving inactive-only
models, tenant scope, stable ordering and cursor semantics. Keep the existing
single request/statement projection. Prove bounded work against skewed retained
history using focused PostgreSQL execution evidence. No cache, materialized view,
new catalog or framework is required.

### FIND-TASK-005-10 — MISSING — Bounded selector pages have no continuation in Overview or Controls

Disposition: CONFIRMED. Scope includes the explicitly requested Overview limit
and the unfinished choice-pagination requirement in UIPERF-005-8.

Authority: REQ-018 inspection/filtering and policy management;
implementation-plan.md hard rule 1; the approved mock
`design/mock/src/admin/GatewayOverview.svelte:34-36`; UIPERF-005-8's one bounded
request per user page/search interaction. Disclosure in task evidence is not an
approved exception to these requirements.

Locations relative to `crates/wyrd/wyrd-server/wyrd-ui/`:

- `src/routes/t/[tenantKey]/settings/(admin)/gateway/+page.server.ts:49-55`
  drops the principal page's `next`; its extra batch resolves only principals
  already referenced by stored policy.
- The same loader at `:76-86` ignores Overview paging and drops its `next`, and
  `:91-103` drops the Controls deployment cursor.
- `Overview.svelte:39-43` offers the first 200 deployment names plus a name
  already selected through the URL, without continuation or search.
- `Controls.svelte:187-199` and `:231-235` offer only the loaded principal and
  deployment choices plus already-stored values.

Starting state and trigger: with 201 deployments or assignable principals, an
administrator tries to select the 201st deployment in Overview, or create a new
limit/budget targeting a principal or deployment beyond the first page. The server
provides a bounded page and continuation, but the UI cannot request or choose the
remaining items. Manually constructing a URL and preserving an already-stored
selection do not supply the missing user interaction. Overview changes from the
base's complete list to this truncation. The task explicitly discloses that
Overview limitation; no contradicting security/spec rule authorizes it.

Smallest correction: consume the existing bounded paging mechanism for these
selectors, exposing continuation or search through the existing UI owners. Keep
the stored-ID batch and selected-name preservation, one bounded request per
interaction, and no startup fetch-all-pages loop. A focused real browser journey
must select an item beyond 200 and create the corresponding policy; request-count
assertions must preserve the bounded interaction budget.

### FIND-TASK-005-11 — EVIDENCE_GAP — The extra-percentile dispute does not measure the disputed target

Disposition: CONFIRMED. Prior closure source: UIPERF-005-1.

Authority: the current review instruction permits dispute only with measured
evidence that the audit target worsens latency; the audit at TASK-005.md:71-74
requires computing percentiles only for displayed groups.

Location: `crates/wyrd/wyrd-server/wyrd-ui/src/lib/gateway.ts:84-90` and the
task's UI performance remediation closure table, the row headed "Percentiles
only for displayed groups".

On Overview load, both exact percentile aggregates still execute for currency
grouping sets whose percentile outputs are discarded. The task disputes changing
that work because its chosen GROUPING SETS implementation computes every
aggregate for every set, and cites one scan over eight rows versus two scans
before. Its overall old/new page timing is also a different comparison: it
includes the removed duplicate scan and administration-request consolidation.
Neither result measures whether the audit's one-scan, selectively computed
percentile target worsens latency.

The overall before/after timings are credible, rather than missing: the scratchpad
`measure/before.json`, `after.json`, `block.ts`, `before.log` and `after.log`
record five samples after one warmup, the declared 60-deployment/1000-version/
30-call seed, and successful measurement selections. All nine reported medians
match their samples. That evidence is accepted for the declared historical
page/form comparison; it does not establish this narrower dispute.

Smallest correction: either implement the conventional selective aggregate while
preserving the one logical scan and exact results, or supply a measured targeted
comparison that supports retaining the additional percentile work. This is a
missing required proof, not a claim that the displayed percentile values are
incorrect. No benchmark framework is requested.

### FIND-TASK-005-12 — REGRESSION — Saving an existing budget leaves contradictory enforcement facts

Disposition: CONFIRMED. This is an affected save-in-place path, rather than a
reopening of TASK-010's cache behavior.

Authority: REQ-018 requires configured limit, current consumption and remaining
allowance from the enforcement owner; the review instruction prohibits correctness
regressions, and implementation-plan.md hard rule 2 prioritizes correct figures.

Location: `Controls.svelte:105-112`, `:132-144` and `:263-264`, relative to
`crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/settings/(admin)/gateway/`;
the action in `+page.server.ts:131-138` and `:168-171`.

Starting state and trigger: load a saved monthly tenant budget of 100 with known
consumption 20 and remaining allowance 80; change its amount to 200 and Save.
The enhanced form prevents invalidation and copies the mutation's governance
sections into stored/draft state. It never replaces or invalidates `data.quotas`.
`enforced` still matches the old quota by subject and period, without checking the
changed configuration. The row therefore shows its saved amount 200 beside
"Limit 100, 80 left" until a reload or navigation. Previously the post-save reload
refreshed these facts. A usage refresh timestamp does not tell the user that the
UI knowingly retained the preceding configuration's limit and allowance.

Smallest correction: reconcile the affected card with enforcement-owned facts
after saving, either using the mutation response/a bounded owner read, or by
explicitly marking the stale facts unknown. Do not calculate durable budget
semantics in the browser or restore a full-page refresh. Extend the focused real
browser journey to save a changed amount on an existing same-subject/same-period
budget and assert current owner facts or explicit unknown state. Preserve the
existing behavior that unsaved edits do not change enforcement facts.

## Reconciled closure and proof

The verdict carries the single acceptance matrix. The following validation notes
explain its scope without replacing the specification or task scenarios.

- UIPERF-005-1: `overviewRead` now emits one query and one logical table source;
  loader assertions pin the actual operation count, and the real Bifrost
  `ui-pages.integration.test.ts:4906` selection compares executed scans and raw
  facts. Multiple usage amounts, absent usage, failed/refused rows, exact token
  totals and interpolated model p95 are asserted. Currency separation and empty
  buckets are asserted in `gateway.test.ts`. The extra-percentile dispute remains
  FIND-TASK-005-11.
- UIPERF-005-2: the query binds scalar `requested_deployment`; capture derives it
  from the requested model and the contract checks their equality. The CallsTable
  layout adds its Bloom declaration. The real two-file/same-hour fixture checks
  files opened 2 to 1 and rows 8 to 2; the nested predecessor predicate opens both.
  Migration of old file layouts is disclosed under the existing rewrite lifecycle.
  The audit asks for sort/Bloom coverage, so the four-sort-key limit does not
  invalidate the implemented Bloom alternative.
- UIPERF-005-3/-6: the tab-specific views replace repeated leaf requests, read
  configuration once and return bounded/keyset pages. Controls reads no retained
  price entries. Model history is separately requested and bounded. The retained
  DISTINCT work is FIND-TASK-005-9; selector reachability is FIND-TASK-005-10.
- UIPERF-005-4: section PATCH and model mutations remove the read-before-write and
  per-version statement loop. Actual sqlx statement capture asserts PATCH 3, add
  and retire 4, full replacement 5 for 0/1/1000 histories, and no price write in a
  limits-only patch. Counts intentionally stop at the commit boundary; the task
  separately discloses post-commit warming, rather than claiming these are the
  complete operation's SQL totals. The later save-in-place table correctly adds
  one model-view read after price mutations.
- UIPERF-005-5: views attach in-memory health without obtaining inference secrets;
  the real-Pg keyless state successfully serves views with multiple managed keys.
  Tenant recording, cooldown, pricing and unknown quota facts remain typed.
- UIPERF-005-7: Secrets uses a bounded joined credential inventory, with one Gateway
  request for the ordinary page. The SQL seam proves shared/unused credentials,
  tenant neighbors and one statement; selected keys beyond a page use a named
  bounded lookup. Source contains More provider keys; the existing real browser
  credential return journey follows both directions.
- UIPERF-005-8: the dedicated ID/label query removes directory counts and role
  enrichment. Real PostgreSQL and HTTP assertions cover 205 principals, suspension,
  exclusion of deleted/admin/foreign entries, exact fields, permissions and one
  statement per page/batch. Controls reuses Settings roles once. New-choice
  reachability beyond the first page remains FIND-TASK-005-10.
- F6: the locked governance replacement compares version content before writes and
  refuses conflicting resends using the existing stable GatewayResourceConflict
  WyrdError and field `pricing[i]`. New inserts strip `active` from entry JSON;
  conflict/retire/omit/delete only alter the active column. The PostgreSQL test
  seeds a legacy row and checks identical version/effective time/entry text across
  resend, refused conflict, replacement, retire and delete. The invocation test
  parks a call across a price change, then checks old version `a-v1`/cost 0.0006
  and new version/cost 0.0012. Architecture records the immutable-version rule.
- More links exist for Deployments, Pricing models and Secrets provider keys;
  their loaders forward cursors to bounded server reads. Overview/Controls remain
  qualified by FIND-TASK-005-10. Enhanced Gateway forms disable invalidateAll;
  browser assertions check no `__data.json` after price, limits, budgets and
  retirement saves. Section responses update the edited card in place; the
  existing-budget enforcement-facts regression is FIND-TASK-005-12.
- Assigned broad-journey corrections preserve refusal recording. Answered-only
  context/usage assertions now explicitly filter `NOT refused`; separate exact
  refused-row assertions retain code, zero attempts and absent usage/cost. Native
  retains five answered first-tenant calls after the prior TASK-010 invalidation
  change. Resilience still checks all retained rows and one span per answered
  call. Peer supplies required timing/attempt fields while preserving the exact
  malformed resolved-model semantic refusal and absence of a retained bad row.
- SQL views and writes use TenantConn and caller-owned commit. Existing migrations
  `20260924000000_gateway_administration.sql` provide tenant/name keys, deployment
  credential-use index, tenant policy singleton, price history keys and forced
  RLS. Principal keyset/batch indexes and forced RLS are in
  `20260601000001_auth.sql`. Read/write permission checks use the existing audited
  owner. New contracts live in wyrd-spec, TS projections are generator-owned,
  errors use WyrdError, and changed routes/methods carry rustdoc, Errors and
  scrubbed tracing. No new cache, materialized view or framework was introduced.

## Execution limits

Evidence scratchpad root is
`/tmp/claude-1000/-home-thorrester-Documents-GitHub-wyrd-worktrees-wyrd-ui-refresh/962c14f9-149f-4ef2-a27f-dd4a8e50721f/scratchpad/`.
The beginning of `t005-f6.log` records nextest run
`cb0e0e36-5b25-4c72-93f4-6f92b26187fd`, with all four focused F6/invocation/
statement-count/inventory selections passing. That file also contains a NUL gap
and an older compile failure tail; the older block is not the successful run.
`bj.log` records two Gateway browser tests passing; `bj2.log` records the Secrets
browser selection passing. `vault.log` records two passing Vault tests. These
task-bound records support the inspected real dependency assertions.

The supplied candidate checkout check log ends `exit 0` and records workspace
all-feature/all-target Clippy, server default-feature Clippy, UI checks with 171
tests, and codegen synchronization. Those checks are accepted. The review inspected
runtime assertions and recorded evidence rather than running broad aggregates or
benchmarks. Historical task results are distinguished from directly executed
candidate checks; builds and mocks do not replace the real PostgreSQL/Bifrost/browser
assertions described above. The task records the exact four assigned gateway
journey selectors and a four-pass result; those results are accepted as the
requested implementer execution record, with assertions independently inspected.
Separate raw passing logs for those four selections were not found in the
available scratchpad, and they were not rerun here. Earlier broad failure logs
are not represented as current execution failures. Logs do not embed the candidate
hash; task evidence supplies their source binding. Overall timing is historical
at the task's declared measurement revisions, rather than a new run of HEAD.
