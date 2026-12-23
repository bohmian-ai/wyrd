# TASK-003 r2 findings validation

Candidate: 1ca8045d7b6c155ad6387d9438d431d29d31eb96. Cumulative task base:
bcf54e2bc. Prior reviewed candidate: f5aef60f6. Approved specification: revision 4.
This is the focused remediation pass under the revised review skill, not a
new discovery pass. The population union is settled by the recorded ruling.
FIND-TASK-003-10 is rejected; FIND-TASK-003-13 covers query-count assertions
only; FIND-TASK-003-15 covers precise stubs for this task's added shapes only.

## Retained findings

### FIND-TASK-003-13 — dashboard page query-count proof remains incomplete

Disposition: CONFIRMED, partially remediated. Classification: EVIDENCE_GAP.
Authority: implementation-plan.md Maintainer hard rule 2 and its explicit
TASK-003 narrowing; REQ-011; existing S04c. No cancellation or in-flight
supersession proof is requested.

Location: crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.integration.test.ts:
4540–4660, the dashboard library/open/range/edit journey. The actual Bifrost
counter is used only in the Service Charts journey beginning around 5543.
Server production owners are observe/dashboards/[id]/+page.server.ts,
[id]/run/+server.ts and components/analytics/service.rs::run_panels.

Starting condition and trigger: open the real dashboard containing the Spans
and Span table panels, which use identical SQL/bindings, then change its range
and arrange/add panels in the draft. Expected proof: the connected page path
asserts actual Bifrost read counts, including request-local deduplication and
no reads from layout-only changes. The existing fixture should execute one
Bifrost read on open and one per range change, despite its two panels.

Actual proof: the journey asserts one dashboard execute HTTP request and one
browser /run request, plus HTTP silence for draft changes. It never reads an
actual Bifrost counter. One execute request can run any number of panel reads.
The isolated pg_analytics dashboard test asserts one Bifrost decision for
duplicate SQL, but does not drive this page/BFF path. Therefore a page-path
regression remains unguarded by the explicitly required count assertion.

The new Service Charts browser assertions do establish five reads on load,
six with a family chart, and one for Preview. Its HTTP silence establishes
zero execution from opening/filling the editor. The recorded four-read-cap
test result also closes the former execution-only subgap. These are retained
as valid partial closure rather than requested again.

Consequence: this is missing mandatory regression evidence, not a claim that
the current dashboard performs excessive reads. Smallest correction: extend
the existing connected dashboard browser journey with actual counter deltas
for load and range execution and zero for layout-only interaction, reusing
the already added harness probe and request tap. A suitable existing fixture
can expose that probe through its existing test-server owner. No production
change, new coordination, cancellation machinery or broad suite is required.

### FIND-TASK-003-15 — several added closed Python shapes remain erased

Disposition: CONFIRMED, partially remediated. Classification: VIOLATION.
Authority: REQ-030; sdks/wyrd-sdk-python/AGENTS.md Stubs; implementation-plan.md
explicit narrowed disposition requiring precise stubs for shapes this task added.

Location: sdks/wyrd-sdk-python/python/wyrd/analytics/__init__.pyi:381–386,
and methods revisions, copy, references, access, grant, revoke and set_maintainer
at approximately 467–588. Governing closed wire shapes are in
crates/wyrd-spec/src/analytics.rs:1041–1051, 1089–1134 and 1184–1230.

Starting condition and trigger: a typed Python caller shares a saved dashboard,
copies an asset, changes its maintainer, or inspects references/revisions/access.
Expected: the added request and response shapes preserve required fields and
closed members from the wire contract. Actual: GrantAssetAccessRequest remains
total=False, with subject: dict[str, Any]; the required subject and level may
both be omitted according to the stub. For example, grant(id, {}) typechecks
against this declaration although the wire contract requires both fields.
copy and set_maintainer accept arbitrary dictionaries. revisions, references,
access, grant and revoke return dict[str, Any] despite their closed revision,
reference and access envelopes. Misspelled response fields therefore become
Any instead of being rejected by static checking.

The candidate correctly adds precise definition, binding, visualization,
layout, create/update and execution discriminant shapes. That is substantial
partial closure. The remaining methods also belong to this task's newly added
analytics API, rather than pre-existing unrelated Python surfaces. The open
result cells and Problem.details are not alleged defects: their owning wire
values are genuinely open. No typed-fixture framework is required.

Consequence: Python loses the required typed contract for ordinary sharing,
maintenance and reference workflows even though runtime server validation
remains intact. Smallest correction: finish authored TypedDicts/required keys
for these existing closed requests and response envelopes, reusing existing
subject types where their shape fits. Preserve wire names and optional fields;
keep truly open values open. Run the existing py:lints and py:typecheck checks.
No runtime model, new dependency or server behavior change is needed.

## Prior finding closure

- Population: CLOSED. Oracle restrict_service_population at oracle/mod.rs:4189
  builds workload.or(subject) as one filter per scan, including subqueries.
  A scan with neither column refuses. The both-column assertion keeps rows
  1, 2 and 4; real Service browser expectations are now 4, 5 and 3. The owning
  architecture states the same union. No spec revision is required.
- FIND-TASK-003-1: CLOSED. RangeSpec::resolve uses strip_suffix and validates
  ASCII digits without byte slicing. The spec negatives include multibyte
  strings; pg_analytics structural-save proof sends 1é and checks 400 and no
  stored asset.
- FIND-TASK-003-2: CLOSED. conform checks temporal x, numeric y, text series/bar
  x and stat cardinality. Unit assertions cover same-name wrong types; the
  real unsaved-definition route checks Int64 x mismatch, fitting stat and
  multirow stat mismatch without modifying the definition.
- FIND-TASK-003-3: CLOSED. update begins with the audited bifrost_query:read
  decision. The recovered manager's PUT is forbidden and revision remains 1.
- FIND-TASK-003-4: CLOSED. check_references consumes counted retained exact
  pins. The real archive-update journey permits rearrangement, refuses an
  additional archived placement and proves the old definition/revision stays.
- FIND-TASK-003-5: CLOSED. grant's traversal keys on asset and exact revision,
  visits both query trees and avoids duplicate grant writes. Real sharing
  proof names only the older private query, then explicitly shares it.
- FIND-TASK-003-6: CLOSED. editedBindings preserves typed bindings for unchanged
  SQL and refuses unsupported SQL edits. The declaration action recomputes
  from the actual original Card. Browser proof verifies a refused SQL edit,
  unchanged old release and identical query/bindings in the title-edited release.
- FIND-TASK-003-7: CLOSED. chartsDefinitions batches all declarations at 24
  panels without slicing off accepted declarations. The 20/21 boundary test
  checks [24] and [24, 1]; the load merges batches and reports later failures.
- FIND-TASK-003-8: CLOSED. run_panels memoizes exact chart and query pins within
  the request, including failures. The real repeated-chart journey measures
  four authorization decisions for the dashboard plus three distinct chart
  pins, alongside real Bifrost SQL deduplication. No cross-viewer cache exists.
- FIND-TASK-003-9: CLOSED. loadCharts chains family execution directly from
  the list promise while unsaved batches run independently. The source no
  longer awaits the built-in execution before starting family execution.
- FIND-TASK-003-10: REJECTED by the explicit ruling; not reopened.
- FIND-TASK-003-11: CLOSED. The mock's wrapping 2:1 panel proportions and
  320px/200px minima now match the production declared-grid/declared/stat rules;
  selected outline and Edit action remain. Recorded matched-width light/dark
  captures cover view and editor. Accepted mock differences remain accepted.
- FIND-TASK-003-12: CLOSED. Service editor Preview uses the shared BFF preview
  route with exact service_uid scope. The browser proves one read and schema
  mismatch visibility without gating save or changing the old Card.
- FIND-TASK-003-13: partial closure only; retained above in narrowed scope.
- FIND-TASK-003-14: CLOSED. Python native list and stub expose keyword-only
  kind, service_family and service_uid and delegate them to the Rust client.
  The real Python journey checks release-only visibility, kind filtering and
  refusal of the other release.
- FIND-TASK-003-15: partial closure only; retained above in narrowed scope.
- FIND-TASK-003-16: CLOSED. The identified helpers now carry role/error rustdoc;
  kind_of's displaced description is restored; spec/SQL helpers and test
  helpers include the identified Errors/Panics sections. No behavior churn
  is requested to satisfy documentation.

## Verification limits

Inspected source and actual assertions, the task's r1 remediation evidence and
merge note, prior validated evidence, and the supplied candidate lint log.
The lint log ends Finished and exit 0. The reported cap-test pass closes that
prior execution subgap; historical missing RED order is not assessed.

A fresh focused Service Charts Vitest invocation through mise did not reach
tests: pnpm attempted workspace setup and failed to open its SQLite store
outside the permitted environment. This is a setup limit, not a product
finding. No fresh Cargo, Postgres or browser pass is claimed. No benchmark was
authorized or run. The known TASK-007 cancellation failure is excluded.

Only the two existing partial closures above remain blocking. No new finding
was originated in this remediation pass.
