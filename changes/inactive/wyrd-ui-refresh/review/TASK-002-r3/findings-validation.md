# TASK-002 r3 findings validation

Recommendation: FIX_REQUIRED. FIND-TASK-002-4 closes. FIND-TASK-002-3 remains open because the new exact-version lookup can exceed the existing filter parser's input limit for an ordinary displayed population.

## Subject and method

Immutable candidate: `24d7c7118b0c1fa01ca0bb3a2ca81dc5d9503ae5`.
Prior candidate: `c7cdcc3b736893402069b4e5d5ef276c9de4fc17`.
Remediation implementation: `3ed9e48794ecbd4eceb4860a9b487171f532a760`.
Original base: `7a875f1fb6175e4e5a22abfa48f640a7895b157f`.
Approved contract: SPEC-wyrd-ui-refresh revision 4. Original task: `changes/active/wyrd-ui-refresh/tasks/TASK-002-observe.md`.

Reviewed the remediation diff, prior r2 verdict and validation, and `TASK-002-R2-visible-descriptions-and-trend-identity.md`. HEAD differs from the implementation candidate only in review records. Scope is prior finding closure and directly affected producers, consumers, validation, authorization, SQL and Chart paths. Unchanged r2 acceptance evidence is carried forward; task-wide discovery was not restarted. CodeGraph was consulted before source tracing.

Applied root and SQL AGENTS.md, spec-driven development, maintainer style, Rust guidance, TESTING.md, UI conventions, the maintainer-designated revised review skill, architecture's same-row Service description projection and Postgres tenant binding, approved requirements REQ-001/005/030, and current implementation-plan description, mock and proportionality rulings. The original task's historical revision/TDD wording does not supersede approved revision 4 or current review instructions.

## Prior finding closure

### FIND-TASK-002-3 — INCORRECT — Exact-identity batching exceeds the existing filter input limit

Closure disposition: REVISED, still open. The original history-displacement case is corrected, but the replacement request builder has a supported-use failure at the same description-resolution owner. A separate focused source validation independently CONFIRMED the new failure path and byte calculation before retention. This remains one finding under its stable ID rather than a second description finding.

Requirement: REQ-001/REQ-005 and the approved Service-description ruling require the available description of the displayed exact Service; REQ-030 preserves existing shared contracts and validation. The parser's existing bound remains valid. No ruling exempts ordinary names or populations below the 200-row display cap.

Location: `crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/observe.ts:1405–1411`, specifically fixed-count `pages` construction and query-string formatting. The affected consumer is the Overview page's description/version line at `src/routes/t/[tenantKey]/observe/overview/+page@[tenantKey].svelte:284`.

Starting conditions and trigger: a tenant has 150 readable, described Service Cards named `checkout-service-000` through `checkout-service-149`, each at version `1.0.0`, and each appears in Overview's selected telemetry range. These are legal 20-character Card names under `wyrd-spec/src/ids.rs:68,452–475`, and all 150 fit the existing display and request-count cap. Opening Overview collects all identities into one Card-list page.

Expected: Overview resolves and displays their available exact-version descriptions through valid bounded Card-list requests. Actual: the generated `name_version in [...]` string is 4516 ASCII bytes, exceeding `MAX_QUERY_INPUT_LEN = 4096` at `wyrd-spec/src/query/parse.rs:7,15–25`. The former name-only filter for these same names is 3608 bytes, so this is also a concrete fix-induced regression rather than an inherited oversized-input case.

Production path: `node.ts:56–58` forwards `cards.list` to the SDK. The TS native listing at `sdks/wyrd-sdk-ts/native/src/cards.rs:417–423` deserializes `ListCardsRequest`; its filter deserializer at `wyrd-spec/src/registry/reads.rs:116–122` calls `MetadataQuery::parse`. Oversized input fails before HTTP and is returned as `WYRD_SPEC_400_VALIDATION` by the native serde-error mapping. `node.ts:134–142` converts the failure into an unsuccessful result; `observe.ts:1411` skips it. The description map therefore lacks every identity on that page, and the already displayed rows fall back to version alone. This is an implementation defect, not merely missing execution evidence.

Evidence and materiality: direct string construction independently calculated 3608/4516 bytes; source establishes deterministic rejection and skipped results. No product-runtime reproduction is claimed. A tenant with 150 conventionally named Services is within the supported visible population and requires neither extreme input nor a race. All descriptions in the page can disappear together.

The implemented positive case is credible: `ui-library.integration.test.ts:780–793` declares 201 historical versions of `fast`, followed by described `fast@1.0.0` and `slow@1.0.0`; `:834–836` asserts both descriptions and batches `[5,2]` for 202 distinct listed identities. The task records two focused real-source Overview seams passing after native rebuild. This establishes removal of history displacement and count-based page splitting, but the fixture's short `svc-NNN` identities do not cross the string-length limit. `ui-pages.test.ts:1863–1873` checks the exact short filter, Service kind, limit, five Bifrost reads and visible description projection. Neither assertion protects the newly violated parser bound.

Smallest correction boundary: retain `name_version` in the existing Card-list filter owner and the exact-identity deduplication, but construct description batches that fit the existing canonical filter's byte limit as well as its 200-result limit. Do not weaken or bypass parser guardrails, sweep family histories, hydrate each row, introduce a lookup framework, cache or durable state, or change authorization. Additional valid bounded pages may be required; the current claim of at most three requests follows only from the count limit and must be updated accordingly.

Observable closure: extend the existing real registry/Overview loader seam with the concrete 150 described exact identities above, consume the real SDK/parser path and assert every description is returned. Assert each generated filter is accepted within the existing byte and count limits, requests are batched after the five unchanged telemetry reads, and no family history/per-row read is used. Retain the >200-version history case, distinct-identity deduplication, empty-load zero Card reads and denied/unavailable behavior. A focused boundary assertion around the actual accepted filter budget is sufficient; no new runtime scaffolding or broad journey suite is required. Use the existing focused `ui-library.integration.test.ts -t 'Overview'` Postgres runner and `ui-pages.test.ts -t 'Overview|trend keys five'` runner, plus ui:check and applicable formatting/lints. Correct the task's request-count evidence to the final bounded flow.

### FIND-TASK-002-4 — CLOSED

The approved mock `design/mock/src/admin/LineChart.svelte:7–13` has circle/solid, square/`6 4`, triangle/`2 3`, diamond/`9 3 2 3`, and cross/`1 3`. `Chart.svelte:102–122` now implements all five trend pairs. `marker()` at `:299` draws the cross as two open strokes; plot `:459` and legend sites `:493,597` stroke it using the series color and width 1.6, so it is visible rather than relying on fill alone.

`ui-pages.test.ts:1797–1821` renders five populated trend series and asserts all five plotted dashes, marker paths and legend pairs, plus cross stroke attributes. The task records the focused six-test pass and all 167 unit tests passing through ui:check. Non-trend style remains explicitly `MARKERS[index % 4]` and `DASHES[index % 5]`; appending the cross to the marker type does not change those consumers. Earlier first-two-series presentation, formatting, interaction and responsive evidence remains applicable. Source and focused component assertions adequately establish this small SVG correction under the conventional UI standard. No new five-environment browser harness is needed. There is no independently inspected new five-series screenshot claim.

## Filter owner and affected invariants

The reserved field is a legitimate extension of the existing Card-list filter, not a parallel contract. `CardFieldResolver` adds `name_version` to its discoverable valid-fields list and maps it to the static SQL expression `(name || '@' || version)` with `ValueType::Str`. It adds no endpoint, schema field, SDK-only interpretation or separate lookup owner. Card names exclude `@`, and version strings are the stored exact version, so the separator does not introduce ambiguity among valid Card identities. Invalid identity strings safely fail to match rather than acquiring authority.

`compile_query` validates the same metadata-query AST. Typed `in` uses `expect_string_values` and one bound string array via `push_typed_array`; values are never interpolated into SQL. The new resolver unit asserts `(name || '@' || version) = ANY($1)`, and the real-source seam exercises production parsing, compilation and execution. Existing operator/type, syntax, complexity and regex validation remain owned by the shared parser/compiler. The defect above is the caller constructing an input beyond that valid owner's limit.

Tenant and kind scope are preserved. `components/cards/routes.rs:393–399` authorizes through the existing Card-list operation and obtains visible Card scopes. `components/cards/service.rs:291–333` opens `registry_tenant_conn(caller.data_tenant_id)` and calls `query_cards` with its `TenantConn`. `queries/cards/list.rs` retains forced-RLS execution and ANDs kind, lifecycle, prerelease, metadata and visibility predicates. The UI explicitly requests `kind: Service`, so another kind with the same name/version cannot displace a Service result. Neither the fixed expression nor a filter disjunction bypasses the authenticated tenant, kind or scoped Card visibility. No raw pool, alternate tenant parameter or expanded permission path is introduced.

The five Bifrost reads and all aggregate SQL are unchanged. Description requests remain dependent on the visible results and execute as one concurrent executor batch, with no per-row hydration or history sweep. Empty results skip Cards; a failed Card page leaves telemetry available. The byte-limit fix must preserve those behaviors. Exact pooled latency, selected activity, retry, query handoff, saved-dashboard copy, SDK summary projection, role validation and navigation retain their prior r2 source-backed acceptance evidence. No unrelated area was reopened.

## Verification and convergence

Inspected actual assertions and the task's r2 remediation evidence: two resolver tests, six focused component tests, two real-source Overview seams, ui:check with 167 tests, codegen:check, 23 Observe journeys and nine focused Observe/UI journeys are recorded passing. The supplied lint log ends `exit 0`; its SHA-256 is `39334af74699cb4958ce1a7ee9ddeb5ab1ea672d5ab92dfda530fa231446cc71`. The unrelated `vala-sql tests::tenant_scoped_query_stubs_do_not_take_raw_pool_executors` failure in `queries/usage.rs` is excluded as instructed.

Independent runtime attempts for the exact resolver test, focused component tests and focused real-source seam stopped before launch: mise could not create its trusted-config symlink under `/home/thorrester/.local/state/mise/trusted-configs` because that filesystem is read-only. No independent runtime pass or assertion failure is claimed. The supplied evidence and source inspection are used as authorized. `git diff --check c7cdcc3b7 24d7c7118` is clean. HEAD remains unchanged.

This is the second remediation attempt. The original version-history displacement is corrected and the fifth style closes; the remaining issue is a fix-induced failure at the same exact-description lookup boundary. It is not a missed unrelated original defect, expanded expectation or contract ambiguity. The next bounded scope is only valid size-bounded description request construction and its focused real-consumer proof. No new durable machinery or specification revision is required. Additional specialist coverage is unnecessary for this bounded owner extension; the tenant/kind/compiler paths were traced directly and the newly identified failure received separate independent validation.
