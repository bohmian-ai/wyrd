---
id: TASK-003-R2-spa-shell
kind: remediation
review_id: task-003-02
spec: SPEC-platform-console
spec_revision: 4
original_task: TASK-003
prior_remediation: TASK-003-R1-spa-shell
base: 843fad2544f2a46d2985239cdc0ee0a676304418
prior_candidate: c2afaab98c2096e02f17ac2dc46a1d09dc6ef847
reviewed_candidate: c573b7a3a272b4784601c3bf892155036f994548
tested_revision: 97039274a1c3faab4f1fed40702ef2500df977fd
findings:
  - FIND-003-1
  - FIND-003-3
  - FIND-003-5
  - FIND-003-7
  - FIND-003-9
  - FIND-003-13
  - FIND-003-14
  - FIND-003-15
  - FIND-003-16
  - FIND-003-17
  - FIND-003-19
  - FIND-003-20
---

# Complete SPA recovery, session reuse and acceptance evidence

A human can recover a failed discovery continuation, page credentials and navigate within a live workspace without redundant session requests. The acceptance journeys establish that private data stays isolated during real identity changes and that the installed application meets the original read, delivery and visual requirements.

Use the original TASK-003 contract, its revision-4 authority and `task-003-02/findings-validation.md`. Preserve all eight closed findings and the credited portions of the remaining findings.

## 1. Complete clean and isolated delivery verification

**FIND-003-1, FIND-003-3 · RT-1**

The current tenant alias, freshness checks and real two-build serving assertions are accepted.

Update `scripts/checks/verify-spa-rebuild.sh` so its controlled source mutation occurs in a disposable checkout or an equivalent isolated source fixture. Keep Cargo's actual embedding and the existing two-build HTTP boundary.

Ensure the invoking checkout and any pre-existing probe pathname survive successful execution, early failure and cleanup unchanged. Do not restore timestamps on caller-owned directories to conceal the verification mutation.

### Closure observations

1. Begin without generated workspace UI output or an existing SPA build.
2. Build the complete release bundle through `scripts/build.sh bundle`.
3. Verify the standalone build and consuming compilation remain successful.
4. Execute the isolated rebuild lane. Confirm stale refusal, changed fingerprint and bytes, corresponding validators, current 304 and prior-validator 200.
5. Confirm cleanup leaves the original source checkout unchanged.

Use the existing commands from a disposable clean checkout.

```bash
mise run ui:build:spa
mise exec -- env WYRD_REQUIRE_SPA=1 cargo build --locked -p wyrd-server --bin wyrd-server
mise run verify:spa-rebuild
```

Run the clean release build with neither generated UI output already present.

```bash
mise exec -- scripts/build.sh bundle
```

Record that execution separately from the standalone build. A shell syntax check does not replace release assembly.

## 2. Measure the real Account SQL owner

**FIND-003-5 · READ-1, READ-3, DATA-1, AC-P**

Reuse `T/pg_browser_sessions.rs::console_account_read_budget_and_zero_bifrost`, `StatementCapture`, the Oracle submission probe and the existing credential paging owner.

The current EXPLAIN adds a tenant predicate absent from `crates/wyrd/wyrd-sql/src/queries/auth/api_keys.rs::page_api_key_metadata`. Exercise the production query and actual tenant context. Keep the plan proof beside its SQL owner where appropriate.

Do not introduce a new index or migration.

### Closure observations

- Both positive controls register on the same probes used for Account.
- Independently seeded results remain correct for one credential, fifty visible credentials and the remaining five.
- Record and pin the actual statement totals and meaningful authorization, coordination and product-read counts per operation.
- A constant additional statement fails the applicable assertion.
- Every measured Account operation and continuation submits zero Bifrost work.
- The production credential query uses the intended seeded access path without a sort or full scan under normal planning.

Preserve the real cursor, independent ID expectations and existing positive controls.

If the actual plan requires a material boundary change or an unauthorized migration, stop with `SPEC_REVISION_REQUIRED`.

## 3. Restore discovery continuation recovery

**FIND-003-7 · RT-4, RT-6, READ-2, PERF-1**

Correct the interaction between `P/routes/entry/WorkspacesVerifyPage.tsx` and `U/app/components/onboarding.tsx::{Proof,Entry}`.

The accepted discovery result must remain available when the continuation GET becomes temporarily unavailable. Expose manual retry through the existing recovery mechanism or an equivalent minimal change at the shared owner. Preserve the existing failure handling for initial proof redemption and other entry forms.

### Closure observations

1. Complete browser-bound discovery with a real continuation.
2. Retain the first results while the continuation fails through the initial attempt and two retries.
3. Show the typed problem and an accessible Retry control.
4. Retry successfully and append the next results without duplicating earlier workspaces or redeeming the proof again.
5. Navigate away during an eligible pending entry GET and observe cancellation.
6. Preserve the existing advertised, disabled and unavailable methods cases and single-attempt mutations.

## 4. Reuse the selected session and complete the shared measurements

**FIND-003-13, FIND-003-14, FIND-003-16, FIND-003-20 · RT-4, READ-1, READ-3, PERF-1, AC-P, AC-I**

Use `P/router.tsx`, `P/lib/queries.ts`, `P/lib/session.ts` and the existing session-owned QueryClient.

The authenticated parent currently runs a stale selected-session prefetch whenever it participates in navigation. Restrict ordinary same-tenant navigation to the already confirmed active session. Retain parallel cold startup, target-workspace validation, explicit reconciliation and identity disposal.

Do not create a second freshness cache, generation field or persisted session record.

Extend `U/app/lib/spa-recorder.ts`, `P/recorder.test.ts`, `P/query-lifecycle.test.ts` and the existing Account journey at their respective ownership boundaries.

### Closure observations

| Interaction | Required observation |
|---|---|
| Cold Account | Exactly one selected-session request overlaps an identified lazy route-module request. All four product requests start before the earliest sibling finishes and return the seeded results. |
| Pending preload and rerender | The existing shared options produce one request for the normalized input. |
| Credential continuation | The genuine returned cursor yields the remaining exact IDs and names in order. Exactly one credential GET occurs. Zero selected-session, profile, methods, enumeration or unrelated product reads occur. |
| Fresh Home and Account return | The active selected session and fresh product results are reused. Observe zero additional selected-session and product reads through settlement. |
| Stale return | An actual return to retained stale settings exposes the previous result while one refresh runs. |
| Inactive retention | Preserve the existing settings-eviction and identity-disposal assertions. |
| Confirmed credential mutation | Refresh only affected credential results. Observe the resulting requests and authoritative updated content. |
| Focus and reconnect | Exercise a mounted QueryClient with a stale active result. No automatic requests occur. |
| Transient failure | Capture the initial attempt, both backoffs, exhausted outcome, absence of a fourth automatic attempt and successful manual retry. |
| Cancellation | Capture the request through cancellation and confirm no automatic retry. |

A quiet interval shorter than a scheduled retry cannot establish terminal settlement. Use observable completion, exhaustion or cancellation alongside request tracking.

Keep the existing live serialized-sibling control. Ensure a known extra request fails the appropriate budget even when it belongs to the selected-session category.

Record sanitized cold and warm first-useful and settlement milliseconds, request totals by category, waves and explicit retry/cancellation observations in the task evidence. No absolute timing threshold applies.

## 5. Exercise affected sibling and delayed identity transitions

**FIND-003-9, FIND-003-15 · RT-4, RT-5, RT-6, READ-2, PERF-1, AC-P, AC-1**

Reuse the bound Rust server, `RequestGate`, existing Account fixture, `SessionController` and authenticated parent. Preserve the already working local-switch behavior, independent source draft and reset notifications.

The current gate cancellation assertion follows tab closure. The required transitions must themselves cause the observable cancellation or isolation.

### Closure observations

| Transition | Setup, action and required result |
|---|---|
| Local workspace switch | Establish populated A and B with distinguishable identities. Hold an A credential read while switching through Account. Observe cancellation, disappearance of A private state, empty Recent, selected B identity, canonical B Home URL and direct B Account. An independent A tab retains its draft. |
| Sibling logout | Hold a real Account read in one active tab. Sign out in another. Observe cancellation, hidden private content and reconciliation in the affected tabs. An independent workspace remains authenticated. |
| Back restoration | Install the delay before restoring the protected page. Observe no prior private content while confirmation is outstanding. Exercise unavailable recovery and successful same-viewer retry. Preserve the existing version-zero regression case. |
| Same-user relogin | Hold an old request, perform a genuine new login for the same user and establish the replacement client before releasing any remaining old work. Verify the old result cannot populate the replacement. |
| Populated refusal | Establish a successful credential query and then refuse that same normalized key. Verify its rows and cache entry disappear while the independent profile and session survive. |
| Provider completion | Open and populate the sibling before provider sign-in. Complete the fixed provider return and observe actual sibling reconciliation, including same-viewer replacement. Verify changed-viewer isolation and unaffected tenant state. |
| Confirmed expiry | Detect loss of a previously live selected session. Observe the affected sibling reconcile without a notification loop or an ordinary Home visit broadcasting a new change. |

Use independent fixture state and observable outcomes. A browser close, ordinary reload, new cursor, synthetic restoration event alone or conditional omission cannot stand in for these transitions.

Keep populated Recent destinations and analytical stream cancellation outside this task.

## 6. Finish the migrated human access journey

**FIND-003-17 · RT-6, AC-1**

Extend the Rust-origin Account branch of `T/identity_ui_e2e.rs::board_ui_journey` and `A`.

Retain the successful provider redirect, valid and revoked invitations, verified signup, discovery, initiating-browser and wrong-browser contact flows, direct-code reset and mailed reset.

### Closure observations

- Configure independently known advertised provider ordering and compare the actual rendered controls in order.
- Establish a mandatory SSO fixture and assert its expected policy directly. Password controls must be absent on the applicable login and invitation surfaces.
- Submit an expired invitation through the migrated browser page and verify refusal without unintended access.
- Preserve invalid and spent reset-code refusal. Cite the applicable unchanged server-only expired-code execution or supply the missing execution.
- Require the mail and provider fixtures in the focused acceptance selection so a successful empty return cannot count as proof of the corresponding journey.

Reuse the existing provider and Mailpit infrastructure. Preserve the fixed redirect and server-owned proof policies.

## 7. Restore visual acceptance evidence

**FIND-003-19 · RT-5, VIS-1, AC-1**

Retain the new keyboard dialog, desktop breakpoint, typography and navigation tests.

Restore the direct 56px rail, initial 208px sidebar, 48px header and 24px status-line assertions previously present in `c2afaab98` at `A:124–127`.

Compare the real Rust-served routes with the six assigned studies.

| Study | Required comparison states |
|---|---|
| Shells | Navigation, collapse, resize, keyboard focus, narrow drawer and theme |
| Workspace entry | Available, disabled and unavailable options |
| Workspace login | Advertised order, mandatory SSO and failure |
| Invitation | Acceptance and expired or refused state |
| Password reset | Mail and direct-code entry |
| Account | Populated and empty credentials, editor, recovery and switching |

Use 1280px, 1440px and the approved narrow width in both themes. Record actual differences against the references, including any intentional deviations. Observe local scrolling, retained identity and actions, visible focus, readable non-color status, applicable code presentation, page overflow and browser errors.

Keep secrets and live proof values out of screenshots and diagnostics. No pixel-perfect threshold or new study is required.

## Verification and handoff

Run the narrow affected lanes, preserving the successful R1 controls.

```bash
mise run fmt:check
mise run check:deps
mise run lints
CI=true mise run ui:check
mise run ui:build:spa
mise exec -- bash -n scripts/build.sh
mise exec -- bash -n scripts/checks/verify-spa-rebuild.sh
mise exec -- git diff --check -- crates/ scripts/ mise.toml
```

Execute the affected Rust SPA and gate tests.

```bash
mise exec -- env WYRD_REQUIRE_SPA=1 cargo nextest run --locked \
  -p wyrd-server --lib --no-fail-fast \
  -E 'test(/http::spa::tests::/)'

mise exec -- cargo nextest run --locked \
  -p wyrd-testing --lib \
  -E 'test(/request_gate::tests::/)'
```

Execute the focused Account measurement under managed Postgres.

```bash
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -c '
set -e
mise run db:migrate:all:inner
WYRD_REQUIRE_SPA=1 cargo nextest run --locked \
  -p wyrd-server --test integration \
  --no-capture --no-fail-fast \
  -E "test(=pg_browser_sessions::console_account_read_budget_and_zero_bifrost)"
'
```

Run any added SQL-owner plan case by its exact nextest selector. Record its actual selection, executed count and result.

Execute the complete Account Chromium branch with the identity providers and managed mail fixture.

```bash
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -c '
set -e
mise run db:migrate:all:inner
export WYRD_REQUIRE_SPA=1
export WYRD_UI_BOARD_SUITE=account
export WYRD_KEYCLOAK_ISSUER=http://localhost:8180/realms/wyrd-test
export WYRD_DEX_ISSUER=http://localhost:5556
unset WYRD_UI_BOARD_FILTER
scripts/identity/with-identity-providers.sh -- \
  cargo nextest run --locked -p wyrd-server \
  --test integration --run-ignored=all --no-capture --no-fail-fast \
  -E "test(=identity_ui_e2e::board_ui_journey)"
'
```

Recheck the legacy production-host journey if shared entry components or build preparation change. Retain the R1 authentication evidence for unchanged consumers and rerun affected cases when their dependencies change.

Append the corrected immutable revision, source object identities, exact executed commands, assertion locations, measured results and sanitized visual differences to `C/tasks/TASK-003-spa-shell.md`.

Submit one immutable candidate against `c573b7a3a272b4784601c3bf892155036f994548`, retaining cumulative context from `843fad2544f2a46d2985239cdc0ee0a676304418`.

## Exclusions

- No TASK-003B host removal or contract consolidation.
- No TASK-004 investigation, Metrics, typed analytical POST or populated Recent implementation.
- No later feature or integrated release certification.
- No additional caching directive from rejected DOM-4.
- No new authentication protocol, generation field or persisted remote cache.
- No migration, durable client behavior or benchmark.
- No reopening of closed findings without a concrete affected dependency or newly validated material defect.
