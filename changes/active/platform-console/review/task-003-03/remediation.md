---
id: TASK-003-R3-spa-shell
kind: remediation
review_id: task-003-03
spec: SPEC-platform-console
spec_revision: 4
original_task: TASK-003
prior_remediation: TASK-003-R2-spa-shell
base: 843fad2544f2a46d2985239cdc0ee0a676304418
prior_candidate: c573b7a3a272b4784601c3bf892155036f994548
reviewed_candidate: c210dfc68e29b97d0b12642c266b8c74b2f56659
tested_revision: fa923d1a9025153e0fd02ca10b3d6a74b40ae849
findings:
  - FIND-003-5
  - FIND-003-9
  - FIND-003-13
  - FIND-003-15
  - FIND-003-17
  - FIND-003-19
  - FIND-003-21
---

# Complete Account acceptance evidence and restore the default browser launcher

Preserve the fourteen closed findings from `task-003-03`. Correct the default launcher regression and establish the remaining observations through the existing production consumers and test infrastructure.

Use the original TASK-003 revision-4 contract and `task-003-03/findings-validation.md`.

The approved behavior is settled. Production corrections are required only where a focused observation exposes incorrect behavior.

## 1. Distinguish actual Account statement work

**FIND-003-5 · READ-1, READ-3, PERF-2, AC-P**

Reuse `T/pg_browser_sessions.rs::console_account_read_budget_and_zero_bifrost`, the existing `StatementCapture` data and Oracle submission probe.

The current table-substring classification misses tenant binding, combines authentication work with credential paging and assigns all methods work to `other`.

Use the actual captured statement owner or SQL shape to distinguish authorization, tenant coordination and product reads.

### Closure observations

- Preserve the absolute statement totals.

| Operation | Statements |
|---|---:|
| Selected session | 9 |
| Profile | 9 |
| Credential page | 10 |
| Methods | 8 |
| Session enumeration | 9 |
| Credential continuation | 10 |

- Identify the measured tenant binding performed through `set_config`.
- Distinguish shared authentication work from credential-page work.
- Account for methods resolution and policy/provider work.
- Pin independently established work-class counts so a same-total substitution between required classes fails.
- Preserve the SQL and Oracle positive controls, zero submissions, independently seeded results, genuine cursor and restricted normal-planner EXPLAIN.

Record the resulting class counts for each measured operation.

Do not introduce a new query, index or migration to satisfy this evidence correction.

## 2. Prove provider replacement and delayed identity isolation

**FIND-003-9, FIND-003-15 · RT-4, RT-6, READ-2, PERF-1, AC-1**

Extend the existing Account browser journey, authenticated parent and Query lifecycle observations at their current ownership boundaries.

Reuse `SessionController`, the session-owned QueryClient, Rust `RequestGate` and existing independently distinguishable fixtures.

### Closure observations

| Scenario | Required observation |
|---|---|
| Same-viewer provider completion | Populate the sibling before a repeated real provider login. Establish distinguishable previous state. Observe the affected sibling discard that state or obtain a fresh authoritative product result after provider return. A successful session check and unchanged username alone cannot pass. |
| Actual protected restoration | Install the delay before restoring the protected document. Observe hidden private content from the actual restoration trigger through successful confirmation. Preserve unavailable recovery and the existing version-zero regression. |
| Populated credential refusal | Refuse an already populated normalized credential query. Observe removal through the actual refusal consumer while independent profile and session state survive. A later GET caused by prior invalidation alone cannot establish eviction. |
| Same-user relogin | Hold old work across a genuine second login and replacement client establishment. Observe confirmed cancellation or completed late delivery before asserting the replacement content and absence of old state. |

For the refusal scenario, retain the existing helper-level test. Add the smallest consumer-level observation that fails when the actual eviction call is omitted.

For relogin, replace the suppressed fulfillment outcome and fixed delay with an observable terminal outcome.

Preserve the accepted switch, sibling logout, changed-viewer provider, independent workspace, confirmed expiry and ordinary Home observations.

Do not add a session generation field, persistent remote cache or second freshness owner.

## 3. Record browser cancellation through settlement

**FIND-003-13 · AC-P, TASK-003 §2**

Reuse `U/app/lib/spa-recorder.ts`, the methods request gate and the existing navigation-away scenario at `A:832–879`.

The current recorder is disposed before cancellation.

### Closure observations

1. Begin browser recording before the eligible request starts.
2. Establish one actual request arrival at the Rust gate.
3. Trigger navigation away.
4. Observe browser cancellation and the corresponding server cancellation.
5. Keep the measurement active through terminal settlement.
6. Assert that no automatic retry occurs.
7. Record the sanitized attempt, cancellation and settlement observations.

The assertion must fail if browser cancellation classification stops working or an additional automatic attempt occurs.

Retain the cold and warm measurements, lazy overlap, genuine continuation budget, retry exhaustion, manual recovery and existing live negative controls.

No absolute latency threshold applies.

## 4. Restore the exact provider assertion and establish expired invitation refusal

**FIND-003-17 · RT-6, AC-1**

Use the existing mixed-SSO methods fixture in `T/identity_ui_e2e.rs` and the migrated invitation journey in `A`.

### Closure observations

- Restore exact HTTP 200 on the mixed-SSO methods response alongside the existing body and policy assertions.
- Submit the independently expired invitation through the real browser signup surface.
- Observe the expected server-owned invitation refusal.
- Establish that the refused submission granted no authenticated access before exercising the valid invitation.
- Preserve the rendered refusal and applicable recovery behavior.

Retain the independently configured provider order, unconditional mandatory SSO controls, valid and revoked invitations, expired and spent reset cases, Mailpit coverage and provider completion.

Do not add another authentication protocol or duplicate the underlying invitation policy in the SPA.

## 5. Correct the empty Account visual evidence

**FIND-003-19 · RT-5, VIS-1, AC-1**

Reuse the existing visual matrix and dedicated empty Account fixture at `A:1434–1467`.

### Closure observations

- Attach browser error observation to the actual empty Account page before navigation.
- Require the delivered empty credential state, including the existing `No keys yet` result, before recording the comparison.
- Establish that the observed state is neither loading nor a failed credentials request.
- Record measured errors for that page.
- Compare the genuine empty state at 1280 px, 1440 px and the approved narrow width in both themes.
- Enable visual output when recording the comparison evidence.
- Record any actual differences or intentional deviations against the existing study.

Preserve the direct geometry, keyboard, typography, status, local scrolling and remaining credited visual comparisons.

Do not add new studies or pixel-difference thresholds. Keep proof values and credentials out of captures.

## 6. Restore the existing default browser journey

**FIND-003-21 · TASK-003 §1, existing launcher contract**

Correct the existing `mise.toml` browser launcher using the managed identity-provider lifecycle and issuer configuration already used by adjacent identity journeys.

The default selection reaches both the mixed-board and Account branches. Account now correctly requires provider fixtures, but the default launcher does not provision them.

Preserve both branches, managed Postgres, mail infrastructure and mandatory provider checks.

### Closure observations

Start from an environment without externally supplied issuer values, Account-only selection or a browser test filter.

```bash
mise exec -- env \
  -u WYRD_KEYCLOAK_ISSUER \
  -u WYRD_DEX_ISSUER \
  -u WYRD_UI_BOARD_SUITE \
  -u WYRD_UI_BOARD_FILTER \
  mise run test:board:ui
```

Establish that the existing launcher provisions its required identity dependencies and successfully executes both browser branches.

Record their actual test selections, executed counts and results, including the provider and visual cases.

The separately configured Account-only command cannot substitute for this launcher observation.

Do not restore conditional early returns or weaken required fixture assertions.

## Verification and handoff

Run the narrow affected checks.

```bash
mise run fmt:check
mise run check:deps
mise run lints
CI=true mise run ui:check
mise run ui:build:spa
mise exec -- git diff --check -- crates/ scripts/ mise.toml
```

Execute the focused Account measurement through managed Postgres.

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

Execute the affected Rust-origin Account branch with the managed provider fixtures and existing visual output configuration enabled.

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

Execute the default launcher independently as specified in §6. Equivalent execution through that launcher may also supply the Account evidence when all required observations and both suite selections are present.

Run focused lifecycle and recorder cases through their existing UI verification owner when those tests change.

Carry forward unchanged release assembly, isolated rebuild, authentication and deployment evidence. Recheck an accepted execution only when its relevant dependency or verification boundary changes.

Append the following to `C/tasks/TASK-003-spa-shell.md`.

- Immutable tested revision and matching source objects.
- Exact executed commands, selected cases and results.
- Observed SQL work classes.
- Browser cancellation and terminal outcome measurements.
- Provider replacement, restoration, refusal and late-response assertion locations.
- Expired invitation refusal and restored HTTP status evidence.
- Actual empty-state visual observations and measured browser errors.
- Default launcher results for both browser branches.

Submit one immutable candidate against `c210dfc68e29b97d0b12642c266b8c74b2f56659`, retaining cumulative context from `843fad2544f2a46d2985239cdc0ee0a676304418`.

## Exclusions

- No TASK-003B cutover.
- No TASK-004 analytical, Metrics or populated Recent implementation.
- No additional product functionality.
- No production session redesign without a demonstrated defect.
- No migration, benchmark or new authentication protocol.
- No replacement of accepted evidence with weaker assertions.
- No reopening of closed findings without a concrete affected dependency or newly validated material defect.

## Completion

All seven retained findings have discriminating observations against the corrected immutable candidate. The existing default browser journey succeeds with its managed dependencies. All fourteen previously closed findings retain their accepted evidence.

Return the candidate for independent closure review.
