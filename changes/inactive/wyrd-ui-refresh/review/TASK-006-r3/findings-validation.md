# TASK-006 r3 findings validation

Subject: candidate a0fefa500f69fdbbef240d42923dbe693f0abbe3; prior candidate 27c03e72c44d4c2c993ef80c79be7dc8352d5adf; cumulative base 1472212fb521b9ac645996e34f8772d2721c8af9. The prior candidate is an ancestor. Review directly inspected git diff 27c03e72c a0fefa500, the current affected source and assertions. HEAD remained the candidate. Only this review directory was written.

This is a focused remediation review of FIND-TASK-006-10 and the correction's affected consumer paths. The approved spec is revision 4. Authority read: the revised task-review skill, TESTING.md and changes/implementation-execution.md from /home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh; root AGENTS.md; changes/spec-driven-development.md; agent_docs/maintainer-style.md; wyrd-ui skill; REQ-020–024 and the relevant original S04b/S05a scenarios; implementation-plan.md maintainer hard rule 2; architecture/wyrd-security-posture.md Platform telemetry and architecture/bifrost-design.md system-owner diagnostics. No nested AGENTS.md was found on the changed UI ancestor paths. The r2 verdict, findings validation and TASK-006-R2-concurrent-performance-loads.md supplied prior closure context. Behavioral proof governs; historical execution-order mechanics do not.

## Prior closure and affected paths

FIND-TASK-006-1..4 and 6..9 remain CLOSED using the unchanged source-backed r2 acceptance evidence. FIND-TASK-006-5 remains REJECTED by maintainer ruling. No unchanged backend, security, SQL or Forge area was reopened.

FIND-TASK-006-10: CLOSED. performance/+layout.server.ts:23-29 retains status-first authorization/configuration decisions. At :33-41 it starts one trace search and returns the promise without awaiting completion. The unchanged +page.server.ts:22-40 awaits only the parent result and starts the metrics batch while that promise remains pending. ui-pages.test.ts:2332-2351 holds the search response, asserts the metrics batch was issued and all panels answered before releasing the search, then checks the returned trace ID. This distinguishes the correction from the prior serial layout.

The query-count assertions at ui-pages.test.ts:2204-2230 cover all five sections with fleet and selected-replica variants: one status, one metrics batch, at most one search; Memory has eight panel reads; active read peak is one for Overview and two elsewhere. The existing refresh assertions at :2311-2329 retain three metric batches versus one search after two refreshes, with a second search on explicit layout reload. Visibility/unmount assertions remain at :2279-2309. Layout and page still pass request.signal to their platform calls; the shared transport still combines it with its deadline. Status denial prevents subsequent reads, and unconfigured sources skip their respective calls.

The changed +page.svelte:137-159 renders the streamed pending state, typed non-2xx trace problem, successful rows and empty answer. Existing per-panel metric errors remain independent of successful metric panels. No backend request, panel selection, query predicate, authorization decision, audit behavior, public contract, dependency or durable owner changed. Native SvelteKit promises and an await block are conventional and proportionate; no unjustified added machinery was found. The newly asynchronous rejection path below is the sole retained blocker.

## Retained finding

### FIND-TASK-006-11 — A rejected streamed trace read escapes handling during navigation

Classification: REGRESSION. Independent disposition: CONFIRMED by a separate focused source validation of the transport and installed framework handling. This is a fix-induced failure path, distinct from the closed scheduling defect.

Authority: approved REQ-024 requires metrics and traces to fail independently where their dependencies permit, and cancels obsolete/disconnected reads; original S05a covers source outage. The correction must preserve concurrent reads under implementation-plan.md maintainer hard rule 2.

Locations: crates/wyrd/wyrd-server/wyrd-ui/src/routes/platform/ui/performance/+layout.server.ts:33-40, +page.server.ts:22-40 and +page.svelte:137-159. Transport: src/lib/server/auth/platform-sessions.ts:54-57, browser-sessions.ts:48-67 and session.ts:181-184, under the same UI root.

Starting conditions and trigger: an authorized administrator changes section or range into a configured non-Overview Performance view through normal SvelteKit data navigation. Status succeeds, the metrics batch remains in flight, and the independent trace request rejects because its connection fails or its response body cannot be read. A disconnected/aborted trace request reaches the same rejection path.

Expected: handle the trace failure immediately at the existing Performance owner and retain healthy metrics; show a safe trace problem without introducing an unhandled rejection or serializing source reads.

Actual and evidence: the new trace promise has only a fulfillment handler. PlatformSession.api calls the shared browser transport, which throws the canonical upstream HttpError after a failed fetch or abort; response.json() can also reject. The framework's SvelteKit 2.70.3 runtime/server/data/index.js:100-123 waits for every server load before constructing the nested-promise serializer. The page load awaits metrics during that interval, so nothing handles the rejected nested trace promise yet. load_data.js returns nested data without attaching a rejection handler. In the supported __data.json navigation path the rejection therefore becomes unhandled before metrics finish, exposing the Node host to its unhandled-rejection policy and preventing reliable source-independent rendering. The Svelte await block also has no rejection branch. The new controlled-pending test exercises only successful trace resolution; existing backend failures are HTTP problem responses, which resolve rather than reject this promise.

This claim is specific to data navigation. Initial SSR's page/index.js attaches its serializer as each server data node completes and is not evidence for the same delayed-handler interval. No production process crash or new runtime failure was reproduced in this sandbox; the defect is established by the concrete transport and framework source path, independently checked. Hypothetical cookie mutation was examined and rejected: ordinary telemetry responses do not set cookies.

Consequence: an ordinary trace transport failure during a supported section/range action can escape request-local handling while a healthy metrics request is pending. This is a material availability regression, not optional hardening or a demand for a new framework.

Smallest correction and closure: immediately settle rejection of the existing trace promise into its existing safe Read failure representation, reusing src/lib/server/problem.ts::safeProblem and the existing trace ConsoleProblem presentation. Preserve the status-first decisions, unawaited concurrent start, one search and one metrics batch, request signals, and metrics-only timer invalidation. Do not add a scheduler, shared process rejection handler, persistence or new endpoint. Add a deterministic case beside the existing pending-search test: hold healthy metrics, reject the trace read while metrics is pending, establish a handled safe trace failure, release metrics and assert its successful panels remain available. Retain the current concurrency/count/refresh assertions. Run the exact affected Vitest selectors and ui:check through mise; reuse the existing connected Performance browser journey for unchanged coverage and exercise its affected navigation/failure path. This bounded correction is recorded here because the maintainer limits r3 records to these two files; no additional remediation file is written.

## Execution evidence and limits

The candidate task's r2 correction records ui:check with 146 passing tests and the exact affected concurrency regression, plus the existing Performance browser selection with two passing cases and 32 captures. Its assertions were inspected as described above. Those supplied successful cases do not exercise rejected streaming promises. Prior connected server/browser evidence remains valid for unchanged behavior; no new Postgres, Rust test suite, benchmark or general harness is required for this UI correction.

Attempted reviewer commands:

- mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-pages.test.ts -t 'Performance|Memory shows each pool'
- mise run ui:check

Both exited 1 before launching a runner: mise could not create its trusted-config symlink under /home/thorrester/.local/state/mise/trusted-configs because that location is outside writable sandbox roots. No local runtime result or Docker availability conclusion is claimed. Supplied implementer evidence is used as authorized.

The supplied /home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-006-r3-lints.log contains successful workspace/all-features/all-targets and server-bin Clippy completion messages. Contrary to the input description, the available file has no final exit-code footer; its successful output and supplied candidate provenance are recorded without inventing one. Rust is unchanged in this remediation. git diff --check 27c03e72c a0fefa500 passed. Source and tests were not edited.

Recommendation: FIX_REQUIRED solely for independently confirmed FIND-TASK-006-11. FIND-TASK-006-10 is closed; no earlier closed finding is reopened. The reconciled requirement/scenario matrix and boundary assignments are in verdict.md.
