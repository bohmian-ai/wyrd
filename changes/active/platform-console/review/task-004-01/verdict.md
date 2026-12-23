# TASK-004 — Independent candidate review

| Field | Value |
|---|---|
| Task | TASK-004 — Investigation |
| Base HEAD | `02760d6e41a1cd9081dc8d788f5603287e3b69bd` |
| Delta SHA-256 | `b67186b865474296beb611069d39aef73e32397739946ba0ff9a13556263a9c9` |
| Review round | `task-004-01` |
| Specification | SPEC-platform-console revision 5 |
| **Verdict** | **FIX_REQUIRED** |

Verified HEAD, manifest checksum and all 60 candidate file hashes. Independent discovery and validation covered browser behavior, verification, analytical SQL, Observe, execution, dashboards and persistence. No files changed or tests executed. The maintainer’s file-size waiver was honored.

## 1. Requirement coverage

| TASK-004 section | Requirements | Result | Assessment |
|---|---|---|---|
| 1. Find the right execution | Q-1, Q-2, Q-4 | **FAIL** | Typed reads exist. Predicate validation, pagination, applied state and Live behavior remain incorrect. |
| 2. Act on a pinned result | Q-4, STORE-2 | **FAIL** | Pinned-result rejection and publication authorization have evidence. Progressive inspection, mutation recovery and retained-history proof remain incomplete. |
| 3. Find a slow trace | Q-5, RT-4, RT-5 | **FAIL** | Typed Observe reads exist. Metrics, pagination, trace context and partial-page behavior violate requirements. |
| 4. Resume from Home or author SQL | Q-6 | **FAIL** | Existing dashboard execution infrastructure is reused. Revision binding, empty layouts and saved authoring are incomplete. |
| 5. Return to a filtered view | Q-2, Q-3, STORE-1 | **FAIL** | Fixed expiry and forced RLS exist. Shared-state validation, restoration and cleanup access paths require correction. |
| Cross-cutting reads | READ-1–3, AC-P | **FAIL** | Excess analytical work and insufficient measurement, pruning and cancellation evidence. |
| Browser transfer | AC-I, AC-2 | **FAIL** | 16 of 29 assigned ledger rows remain Open. Several PASS entries exceed their actual assertions. |

## 2. Validated blocking findings

Paths below use these repository-relative prefixes.

- `UI` = `crates/wyrd/wyrd-server/wyrd-ui`
- `A` = `crates/wyrd/wyrd-server-analytics/src`
- `V` = `crates/wyrd/wyrd-server-verification/src/control`
- `SQL` = `crates/wyrd/wyrd-sql`
- `T` = `crates/wyrd/wyrd-testing/tests`

### FIND-004-1 — INCORRECT · Q-2 predicate validation

**Location:** `A/query/floor.rs:539–565,588–595,723–738`

The compiler accepts invalid scalar signatures such as `lower(status,status) = 'x'`. Invalid expressions can reach analytical execution instead of receiving the required validation failure before submission.

**Fix:** Validate scalar arity, operand types and boolean result types against the selected domain. Assert `WYRD_VALA_400_QUERY_INVALID_SQL` and zero Oracle submissions for invalid expressions.

### FIND-004-2 — INCORRECT · Q-2, Q-4, READ-1 pagination

**Location:** `V/search.rs:185–219,249–255,292–319,561–575`

Grouped ordering includes a key absent from continuation predicates. A page ending at group A, timestamp 1 can skip group B, timestamp 2. Nullable ordering loses unfinished executions, fractional duration keys lose precision, and facet offsets accept unrelated or malformed continuation state.

**Fix:** Encode and seek the complete ordered tuple, preserving group, null rank, exact value and execution identity. Bind facet continuation to its population. Traverse tied, fractional and unfinished fixtures without omissions or duplicates.

### FIND-004-3 — INCORRECT · Q-2 validated investigation state

**Location:** `UI/spa/lib/time.ts:65–78`, `UI/spa/router.tsx:215–236`, `UI/spa/features/verify/VerifyPage.tsx:334–350,532–539,698–713`

Reversed bounds silently resolve to defaults. Verify commits trimmed draft input before successful validation, allowing a rejected edit to replace the previous valid result.

**Fix:** Reject invalid route state before analytical work. Preserve raw input through validation and retain the previous committed population on failure. Cover reversed bounds, oversized whitespace-padded input and invalid edits.

### FIND-004-4 — INCORRECT · Q-2, RT-4 Live refresh

**Location:** `UI/spa/features/verify/VerifyPage.tsx:290–332,454–457,723–729`, `UI/spa/features/observe/ObservePage.tsx:317–352,577–580`

Live requests advance the upper bound but discard unheld results and invalidate queries containing the previous bounds. Resume repeats that problem. Timers lack complete hidden-tab, overlapping-request and scroll-hold protection.

**Fix:** Commit one current window per visible, coalesced cycle across affected reads. Retain held arrivals by distinct identity and reveal the latest population on Resume. Verify actual ten-second requests, repeated arrivals, pause and departure.

### FIND-004-5 — MISSING · Q-4 execution investigation

**Location:** `UI/spa/features/execution/ExecutionPage.tsx:55–71,340–405,437–449,720–740`

Execution consumes `result_id` but lacks the required section, requirement, invocation, report and finding selection flow. Flat summaries do not provide the authored-step graph, independently authorized exact definition or completed-failure selection behavior.

**Fix:** Bind selection to validated deep links. Load the exact permitted definition, retain recorded fallback, connect authored steps to exact invocations and fetch selected evidence progressively. Exercise the same selections through reload and Back.

### FIND-004-6 — INCORRECT · Q-4 mutation recovery

**Location:** `UI/spa/features/execution/ExecutionPage.tsx:167–203,218–232`

After a lost cancellation or approval response, prefix invalidation does not reconcile the exact mutation outcome. Failed readback produces a generic unavailable state instead of explicitly reporting an unknown outcome.

**Fix:** Perform one exact readback after an ambiguous response, distinguish confirmed and unknown outcomes, and prevent mutation replay. Exercise concurrent actions, lost responses and failed readback.

### FIND-004-7 — VIOLATION · Q-4, READ-1 optional projections

**Location:** `V/search.rs:641–652,686–725,779–832,886–901`, `V/service.rs:315–317,353–369,394–397`, `UI/spa/features/execution/ExecutionPage.tsx:101–119`

Input, group, drift and review projections reload full execution status before their own statements. This exceeds the approved 1/1/2/1 analytical budgets. The SPA also requests 50 invocation/publication entries instead of 200 and loads unnecessary details for Drift.

**Fix:** Resolve recorded-parent authorization and pinned identity within the targeted projections. Remove redundant detail reads, restore prescribed page sizes and measure actual Oracle submissions separately for each optional operation.

### FIND-004-8 — INCORRECT · Q-4 drift history

**Location:** `V/search.rs:816–833,859–868,1084–1099`

The inclusive `ended_at <=` history predicate includes the selected execution itself and can displace the thirtieth predecessor.

**Fix:** Seek strictly before the selected `(ended_at, execution_id)` tuple. Assert zero predecessors for the first execution and 30 exact preceding identities across timestamp ties.

### FIND-004-9 — INCORRECT · Q-5 Observe paging and filtering

**Location:** `A/observe/service.rs:753–780,804–816`, `UI/spa/features/observe/ObservePage.tsx:120–121,520–529,1093–1125,1157–1186`

Cross-trace span ordering lacks `trace_id` as a final discriminator. Identical span IDs with tied sort values can skip records. Traces and Spans do not expose continuation controls. GenAI model and HTTP method facet interactions do not apply their selections.

**Fix:** Include trace identity in ordering and continuation, wire both page controls and commit each supported facet. Test repeated span IDs across traces and exact subsequent-page identities.

### FIND-004-10 — VIOLATION · Q-5, READ-1 Observe and Metrics

**Location:** `UI/spa/features/observe/ObservePage.tsx:98–107,266–281,405–449,1273`, `A/observe/service.rs:300–303,1384–1444`

Closed Overview selectors incur nine HTTP requests and ten analytical statements against the approved eight/eight. Metrics automatically selects a chart and requests group keys. Histogram calculations omit required bounds/reset semantics, grouped selection occurs after plotting, and only the first series renders.

**Fix:** Defer optional controls, start names and recorded points together, restore bounded group selection and temporality-aware histogram calculations, and render every selected series. Prove the closed-state budgets and exercise resets, histograms and a 21-group population.

### FIND-004-11 — INCORRECT · Q-5 Trace continuity and correlation

**Location:** `UI/spa/features/trace/TracePage.tsx:102–103,176,198–206,250–252,299–347,401–406,441–448,541`, `UI/spa/lib/queries.ts:689–695`

A failed Load More hides previously loaded rows. Missing parents are labeled orphan before paging completes. Correlated logs omit selected span identity. Incoming filter criteria are lost. The graph does not render directed relationships, and the inspector lacks the required shared semantic icons and resizable dock.

**Fix:** Preserve loaded pages with inline retry, defer absence conclusions, carry the originating population and both correlation IDs, and restore directed graph and inspector behavior. Verify a later-page selection across a 10,000-start-time tie, including failure and retry.

### FIND-004-12 — INCORRECT · Q-6, READ-1 Home and dashboards

**Location:** `UI/spa/features/home/HomePage.tsx:64–82,296–323`, `UI/spa/features/dashboards/DashboardPage.tsx:58–59,80,94–104,243–247`, `A/analytics/service.rs:2583–2592,3041–3046`, `UI/spa/components/Charts.tsx:313–343`

Home defaults to 24 hours instead of six and executes explicitly empty saved layouts. Dashboard execution omits the displayed revision, allowing a concurrent edit to pair an older layout with newer results. The verdict chart plots only the first returned series.

**Fix:** Use the approved window, skip empty execution, pin the displayed revision and render every verdict series. Test an intervening edit, saved-empty layout and mixed verdicts in the same bucket.

### FIND-004-13 — MISSING · Q-6 saved query and chart authoring

**Location:** `UI/spa/features/query/QueryPage.tsx:109–138,179–202,323–333`

Opening a saved asset from Recent restores its ID without loading its authorized SQL and revision. Saving can create another asset. Saved chart revision and explicit preview workflows are incomplete.

**Fix:** Hydrate authorized saved definitions and revisions without automatic execution. Update using the existing revision contract. Exercise reopen, explicit preview, conflicting edits and access loss.

### FIND-004-14 — VIOLATION · Q-3, STORE-1 short-link authorization

**Location:** `crates/wyrd-spec/src/short_link.rs:76`, `A/short_links/service.rs:64–71,147–153,180,212–224,278–311`, `UI/spa/features/shortlink/ShortLinkPage.tsx:31–48`

Arbitrary JSON and a top-level blacklist permit malformed or nested non-navigation state. Missing dashboard identity can skip target authorization. Conflicting asset identifiers authorize one reference while the UI selects another. Missing execution or trace identity broadens navigation.

**Fix:** Use closed, route-specific navigation contracts. Require consistent target identity and revision before persistence and disclosure. Reject malformed, conflicting and nested forbidden state. Verify denial returns no protected filter text.

Subsequent asset reads retain their own authorization. The confirmed defect concerns authorization before navigation-state disclosure.

### FIND-004-15 — INCORRECT · Q-3 shared-view restoration

**Location:** `UI/spa/features/verify/VerifyPage.tsx:195–217,489–499`, `UI/spa/features/observe/ObservePage.tsx:582–591`, `UI/spa/features/shortlink/ShortLinkPage.tsx:65–75`, `UI/tests/board.integration.test.ts:548–550`

Share omits active structured filters. Dashboard sharing also loses revision and displayed bounds. Resolution replaces the opaque link with expanded plaintext navigation, and the browser test explicitly expects that behavior.

**Fix:** Round-trip the complete committed population, fixed bounds and authorized saved revision. Render under the opaque URL through reload. Replace the incorrect browser expectation and verify long encoded filters retain their exact meaning.

### FIND-004-16 — VIOLATION · STORE-1 cleanup access path

**Location:** `SQL/migrations/20261202100000_short_links.sql:19–33`, `SQL/src/queries/short_links.rs:129–131,164–169`

Cleanup uses global expiry ordering and an additional global index instead of the specified tenant-leading cleanup path. Tenant lookup also duplicates the RLS predicate, masking isolation-policy failures in the current test.

**Fix:** Drive bounded operator cleanup through the approved tenant-leading expiry path. Remove the redundant tenant predicate from the `TenantConn` lookup. Preserve migration immutability and forced RLS. Prove the production cleanup plan and isolation independently.

No cross-tenant disclosure was demonstrated.

### FIND-004-17 — EVIDENCE_GAP · READ-1–3, AC-P, STORE-1/2

**Location:** `T/server_verification/pg_verify_search.rs:175–275,333`, `T/server_registry/pg_observe.rs:166–241,532–550,599–642`, `T/server_registry/pg_analytics.rs:3048–3078,3099`, `T/server_verification/pg_verification_routes.rs:3478–3523`

Recorded evidence does not establish:

- Exact authorized identities and SQLx/Oracle budgets at one and fifty populated records.
- Actual scan predicates, bounded ordering, checkpoint joins and trace partitions touched.
- Cancellation before submission and resource release during collection of the new typed reads.
- Default and overridden expiry, independently enforced RLS and measured link-operation budgets.
- Retained judgments after cleanup, a newer judgment and removal of the definition.

**Fix:** Extend the existing owner tests with positive probe controls, exact expected populations, behavioral plan assertions, cancellation observations and retained-state transitions. Preserve the existing publication grant differential, which already has credible coverage.

### FIND-004-18 — EVIDENCE_GAP · Browser transfer, AC-I, AC-2

**Location:** `changes/active/platform-console/acceptance.md:375–379,387–395,397–399,403,410,413,476,498,501`, `UI/tests/board.integration.test.ts:392–410,444–480,482–550,658–698`

Sixteen assigned transfers remain explicitly Open. Several PASS claims are unsupported by their assertions. For example, Verify checks request presence without comparing all 50 ordered identities or proving concurrency. Cancellation uses direct requests against other queued identities without proving the selected durable outcome. Trace checks labels without proving graph edges or boundary paging.

**Fix:** Restore the assigned browser observations using the existing launcher and recorder. Cover held and reversed responses, retry policy, polling, identity replacement, exact selection, cross-tenant isolation, trace virtualization, dashboard concurrency and selection recovery. Update ledger status only against executed assertions.

## 3. REM-004-01 — Bounded remediation plan

Keep the correction within revision 5 and the existing TASK-004 owners.

| Pass | Findings | Required closure |
|---|---|---|
| 1. Correct analytical contracts | 1–2, 7–10 | Complete predicate typing, exact continuations, targeted projections, strict history and bounded Metrics semantics. |
| 2. Restore investigation behavior | 3–6, 11 | Validated applied state, coherent Live cycles, progressive execution selection, mutation reconciliation and complete Trace interaction. |
| 3. Restore saved and shared state | 12–16 | Revision-pinned layouts and authoring, typed authorized sharing, opaque URL restoration and tenant-leading cleanup. |
| 4. Close proof gaps | 17–18 | Extend existing PostgreSQL/Bifrost and Chromium journeys. Reconcile every assigned transfer against observed behavior. |

Rerun the affected focused integration tests, predicate tests, UI checks, contract and isolation checks, formatting, clippy and unfiltered `mise run test:board:ui`. Record the corrected candidate checksum and actual measurements for independent closure review.

**Acceptance remains withheld until FIND-004-1 through FIND-004-18 are closed.** No scope expansion or unrelated governance remediation is required.