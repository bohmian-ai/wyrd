# TASK-006 r4 findings validation

Recommendation: PASS. FIND-TASK-006-11 is CLOSED. No new blocking finding remains.

## Immutable subject and authority

Candidate: 18271ca1584341ede81d88b67c9e02e9307d4f30. Prior candidate: a0fefa500f69fdbbef240d42923dbe693f0abbe3. Cumulative base: 1472212fb521b9ac645996e34f8772d2721c8af9. The review directly inspected git diff a0fefa500 18271ca15. The three changed files are the Performance layout, its existing UI unit test file and the original task's r3 correction evidence. HEAD remained the candidate; source and tests were not edited.

The approved authority is changes/active/wyrd-ui-refresh/spec.md revision 4, particularly REQ-024 independent source failure and REQ-001 safe-problem presentation. Original task S04b/S05a and implementation-plan.md Maintainer hard rule 2 identify the affected bounds, refresh, outage and concurrent-read scenarios. The task's older revision frontmatter does not supersede the approved revision.

The revised wyrd-task-review skill, TESTING.md and changes/implementation-execution.md were read from /home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh as instructed. Applicable root instructions, changes/spec-driven-development.md, agent_docs/maintainer-style.md, the wyrd-ui skill, architecture/wyrd-security-posture.md Platform telemetry and architecture/bifrost-design.md system-owner diagnostics were consulted. No nested AGENTS.md applies on the changed UI ancestor paths. CodeGraph was tried first for the loader; it returned unrelated symbols rather than that file, so the precise affected source was read directly.

This is a focused remediation validation using the designated TASK-006-r3 verdict.md and findings-validation.md. It checks the sole open finding and the latest diff's affected paths, without restarting discovery or changing the acceptance contract. The reconciled coverage matrix and boundary assignments are in verdict.md.

## FIND-TASK-006-11 closure

Disposition: CLOSED. The previously confirmed REGRESSION is corrected at its existing owner.

UI paths in this section are relative to crates/wyrd/wyrd-server/wyrd-ui. src/routes/platform/ui/performance/+layout.server.ts:33-43 now attaches a rejection handler synchronously while constructing the streamed trace promise. The handler follows both the transport call and the asynchronous response conversion, so a rejected transport, abort or rejected successful-response body read settles into the existing Read failure representation. It reuses src/lib/server/problem.ts:27-39 safeProblem, which projects known canonical problems or the safe internal problem without arbitrary transport details.

This closes the interval identified in r3: even while the child metrics load is pending and SvelteKit has not yet attached its nested-promise serializer, the trace promise already has rejection handling. It no longer needs the framework or the browser's await block to catch that rejection. No process-global rejection handler was added to production.

src/routes/platform/ui/performance/+page.server.ts:22-40 still starts metrics after parent status is available without awaiting the nested traces promise. src/routes/platform/ui/performance/+page.svelte:137-159 still presents a failed Read through the existing ConsoleProblem inside the trace region, independently of metric panels. The correction preserves one trace search, one metrics batch, status-first denial/configuration decisions and request.signal forwarding. It adds no scheduler, queue, endpoint, dependency, persistent state or duplicate orchestration.

The new regression at src/lib/ui-pages.test.ts:2354-2386 invokes the actual layout and page loaders. It rejects the search while a separate promise holds healthy metrics, yields a turn before awaiting the trace result, checks that no unhandledRejection was observed, and checks the exact safe internal problem. It then releases metrics, renders the actual Performance page and asserts both the healthy Gate chart and the safe problem in the trace region, excluding the transport hostname. The process listener is test-local and removed in finally. The short timer allows Node's unhandled-rejection delivery to be observed; the held metrics promise controls the relevant dependency rather than relying on a guessed response duration. This is conventional, proportionate proof for the corrected UI owner.

## Affected-path regression check and carried evidence

The unchanged success/concurrency test at ui-pages.test.ts:2332-2351 holds traces and proves that metrics answer before traces are released. Query-count assertions at :2204-2230 cover every section and fleet/replica variants, retaining status first, one metrics batch, at most one search, unique panels and the one/two-read concurrency peaks. The refresh test at :2311-2329 retains three metrics batches versus one trace search after two refreshes and a second search on explicit reload. Visible/hidden/unmount assertions at :2279-2309 remain intact. The correction alters neither their paths nor their assertions.

The returned trace data shape, existing HTTP-problem conversion, empty/success rendering, source availability checks and cancellation signals are preserved. The shared platform session still delegates to the browser transport, whose fetch failure or abort throws a canonical upstream problem; safeProblem preserves its known code. The raw Error used in the new test additionally proves that unexpected diagnostic text is replaced safely.

FIND-TASK-006-1..4 and 6..10 remain CLOSED using prior source-backed acceptance evidence. FIND-TASK-006-5 remains REJECTED by ruling. The unchanged adapter, producer, admission, authorization, projection and Forge boundaries retain prior coverage. No changed dependency or material new defect invalidates that evidence; none was reopened. No unjustified new machinery or fix-induced regression was found in the bounded diff.

## Execution evidence and limits

The candidate original task's r3 correction records mise run ui:check with 147 tests passed, a pre-fix failure without the catch, and the existing connected Performance browser journey C7 with two passing cases and 32 captures in c7-r3.log. These are supplied implementation results, not reviewer executions. The assertions described above were independently inspected. The focused loader regression supplies the rejection-window proof, while the connected journey remains the production navigation, rendering and source-failure evidence; no new server harness or browser transport fault injector is required for this correction.

Reviewer attempts, with CARGO_TARGET_DIR=/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh-TASK-006/target and CARGO_BUILD_JOBS=8:

- mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-pages.test.ts -t 'Performance|failed trace read while metrics are pending|Memory shows each pool'
- mise run ui:check

Both exited 1 before launching a runner. Mise could not create its trusted-config symlink under /home/thorrester/.local/state/mise/trusted-configs because that location is read-only in the sandbox. No fresh runtime success or Docker availability result is claimed. Supplied evidence and source inspection are used as expressly authorized.

The supplied /home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-006-r4-lints.log contains successful workspace/all-features/all-targets and server-bin Clippy completion output. The actual four-line file has no exit-code footer despite the request's description; no footer is inferred. Rust is unchanged from r2, so no Rust rerun is required. The focused git diff --check passed.

Convergence is achieved: the prior streaming failure regression is corrected by immediate conventional promise handling, concurrent metrics remain available, and no new requirement or broader machinery was introduced. No remediation record is needed.
