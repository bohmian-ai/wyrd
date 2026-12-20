# TASK-003 R4 independent closure validation

| Field | Value |
|---|---|
| Review | `task-003-05` |
| Task | `TASK-003` |
| Remediation | `TASK-003-R4-restoration-privacy` |
| Authority | `SPEC-platform-console` approved revision 4, commit `8b9714377d452a0429e68c11a2522d76be153441`, blob `4f297594e7c83180d1207cceb2b4e7963efaa6e8` |
| Cumulative base | `843fad2544f2a46d2985239cdc0ee0a676304418` |
| Prior candidate | `9bb93f100b0aa4356667f95c29328be6d3e47844` |
| Prior review commit | `6e5d4e2dc7af75c9ae07a94cfc0c47d51b08b5cb` |
| Tested revision | `f9458faf23a65969c1dd78edaabd7232e4f0c579` |
| Evidence candidate | `5dfcc5133375190b1246fa38ba1b70b70b3b2499` |
| Disposition | **PASS** |

**FIND-003-15A closes.** The twenty other finding dispositions and
accepted parts 15B and 15C remain intact. All 21 parent findings are
closed. No new blocker or lost or weakened assertion remains.

## Review basis

The approved revision requires reconciliation before protected
restoration, distinct handling of refusal and unavailability, and
observable isolation across delayed identity transitions.

RT-4, READ-2, PERF-1 and AC-1 apply through TASK-003 §2 and the prior
remediation scenarios.

The later revision 5 at candidate HEAD does not change the assigned
review scope.

The comparison against `9bb93f100` contains the three prior review
documents, 17 appended task evidence lines and one changed test.

The production owners, fixtures, test launcher, configuration,
measurement helpers, build inputs and other tests are unchanged.

Compared with `6e5d4e2dc`, the only source difference is 21 insertions
and four deletions in the existing Account journey.

Tested source and evidence candidate differ only by the appended task
record.

## Reference conventions

| Prefix | Repository-relative path |
|---|---|
| `S/` | `crates/wyrd/wyrd-server/` |
| `T/` | `crates/wyrd/wyrd-server/tests/integration/` |
| `P/` | `crates/wyrd/wyrd-server/wyrd-ui/spa/` |
| `A` | `crates/wyrd/wyrd-server/wyrd-ui/app/lib/account.integration.test.ts` |

Source references denote the reviewed candidate unless another revision
is explicitly identified.

## FIND-003-15 — CLOSED

**Prior classification** EVIDENCE_GAP

**Validation** CONFIRMED closed for part A. Parts B and C retain their
accepted evidence.

### 15A — Cold history restoration

`T/identity_ui_e2e.rs:1429–1453,1533–1608,2008–2025` selects the
Account file, supplies a bound Rust server and seeded tenants, passes
the filter, tears down the fixture and propagates failure.

`P/router.tsx:188–202` starts the selected-session query.

`P/lib/queries.ts:40–54` sends the tenant-specific request and selects
the matching session.

`S/src/auth/browser.rs:463–518` validates the selected cookie and live
session before returning metadata.

`P/routes/tenant/TenantLayout.tsx:77–146,237–285` separates checking,
unavailable, manual reconciliation and authenticated rendering.

`A:1070–1111` installs an init script before navigation. For the intended
Account path and `back_forward` navigation it arms one document observer,
samples immediately and checks document mutations and `pageshow` for
profile, credential rows, Recent and the private username.

The sole disarm operation clears the flag and disconnects the observer.
There is no rearming or reset of the reveal collection within the restored
document.

`A:1139–1219` installs the tenant-specific interception before genuine
Back. The held check establishes the restored path, navigation type,
armed observer, empty record, absent profile and visible checking state.

The transient failures reach visible Retry, at least three attempts, no
profile and an empty reveal record.

`A:1176–1186,1222–1239` orders manual recovery as follows.

1. The route fetches the genuine matching upstream response and records
   its status before signaling arrival. Browser delivery waits on
   `retrySuccessGate`.
2. After arrival the test requires upstream HTTP 200, zero profile
   elements, an armed observer and an empty reveal record.
3. Only then does it disarm and release delivery. The route fulfills
   from that same response without a replacement status or body.
4. The browser must receive a matching 200 and render the expected
   workspace A username in the profile.

An early call to the existing disarm operation fails the armed assertion.

A recorded reveal survives until the final check.

A failed upstream response cannot satisfy the independent status
assertion.

A missing or unusable delivered response cannot establish profile
recovery.

This closes the prior unobserved upstream round trip using the R4
packet's held-response option.

The observation boundary is genuine upstream confirmation while delivery
is held. The test deliberately permits authenticated rendering after
release.

### 15A — Populated persisted-page reconciliation

`A:1239–1279` begins with the recovered authenticated profile in the same
document.

It replaces the route interception, dispatches synthetic `pageshow` with
`persisted: true` and holds the first selected-session request.

`P/routes/tenant/TenantLayout.tsx:108–146,182–192,237–285` invokes the
existing reconciliation path independently of a positive controller
version.

`P/lib/session.ts:271–292` owns identity binding and visibility.

| Prior assertion | R4 observation |
|---|---|
| `c210dfc68:A:1082` | `A:1270–1272` requires zero profiles and visible `Checking session` before releasing the populated hold. |
| `c210dfc68:A:1086` | `A:1273–1276` requires visible Retry, at least three attempts and zero profiles before restoring availability. |

`A:1277–1279` retains manual Retry, the original username and route
cleanup.

A cached profile remaining alongside Retry fails before recovery.

Both cold-document assertions remain in place.

This is a separate synthetic persisted event, with no claim of native
BFCache execution.

### 15B — Populated resource refusal preserved

`A:1281–1330` retains the populated page-one refusal, 200 creation,
403 refetch, row removal, preserved profile and route, and successful
return.

`P/primitives.dom.test.tsx:215–260` directly checks removal of the
existing normalized cache entry after one exact refused refetch and
preserves profile and session references.

This distinguishes eviction from ordinary invalidation.

The helper coverage in `P/spa.test.ts:84–103` is unchanged.

The prior consumer-level evidence and R4 focused browser execution
remain applicable.

Part B remains closed.

### 15C — Same-user relogin preserved

`A:1332–1448` still correlates the old request with browser abort,
rejects normal completion and requires the following Rust gate state
before release.

| Observation | Count |
|---|---:|
| Arrivals | 2 |
| Cancellations | 1 |
| Completions | 0 |
| In flight | 1 |

The matched replacement response must contain the independent marker
and render it.

Warm return adds zero credential GETs and Recent stays empty.

Step 2550 records `TASK003_RELOGIN_OLD_OUTCOME=cancelled`.

Part C remains closed.

## Prior closure and assertion comparison

The source-backed dispositions in
`../task-003-04/findings-validation.md` remain applicable.

The comparison showed no affected dependency outside the corrected
scenario.

| Stable IDs under `FIND-003-` | Evidence retained |
|---|---|
| 1, 2, 3, 4 | Build, embedding, isolated rebuild, routing, cookie, Origin and response checks retain their prior owners and fixtures. |
| 5, 16, 20 | SQL work classification, tenant binding, Oracle controls, indexed pagination, genuine continuation and session reuse are unchanged. |
| 6, 7, 8, 17, 18 | Missing chunk and draft, discovery continuation, password handling, provider status, invitation refusal and key lifecycle assertions are unchanged. |
| 9, 10, 12 | Provider replacement, version-zero manual recovery, shared logout and expiry retain their observations. R4 also restores both populated privacy assertions. |
| 11, 19 | Keyboard, responsive shell and visual evidence retain their prior scope and capture limitations. |
| 13, 14 | Browser cancellation through settlement, native query lifecycle and selective refresh retain their probes and controls. |
| 21 | Managed provisioning, both default suite selections, teardown and failure propagation are unchanged. The prior aggregate remains red for two deferred Board cases. |

`A:1112–1137,1450–1522` preserves switch cancellation, independent
draft and identity, ordinary Home, sibling logout, confirmed expiry,
bounded sibling checks and unaffected workspace B.

The changed journey has no conditional exit around restoration or those
downstream assertions.

Of the four deleted lines, two are comments, one projects the observer
without `armed`, and one checks the empty record inline.

The replacement projection preserves its existing fields and the
replacement assertion checks emptiness on the same snapshot as `armed`.

No assertion was removed without equal or stronger proof.

## Verification and limits

The appended R4 task record attributes the run to `f9458faf2`.

The inspected log is:

    /Users/stevenforrester/.gemini/antigravity-cli/brain/af8b0a3f-4560-469b-9c92-360b88377800/.system_generated/steps/2550/output.txt

| Evidence | Result |
|---|---|
| Lines 1–2, 21–67, 170, 206, 219, 237–238 | Exit 0 in 2m59s. UI checks passed 54 files and 330 tests, including the mounted refusal, lifecycle and SPA test files. |
| Lines 258, 1437–1438, 1460–1467 | The named delayed identity case passed in 6,337 ms. One Account case ran and nine were filtered out. |
| Lines 1478–1482 | `identity_ui_e2e::board_ui_journey` passed. Nextest reported one of one in 22.175 seconds summary time. |
| Independent Git checks | Scoped `git diff --check` passed for the cumulative, prior-candidate and persisted-review ranges. |

The log identifies the executed case.

The ordered assertions are established by source and successful execution
of that case.

The log does not independently print each intermediate DOM value or a Git
revision. The task record supplies revision attribution, and Git confirms
source identity.

No independent build, database or browser run was performed in this
read-only review.

R4 adds no production wait, persistent state, shipping surface or change
to authorization.

The previous incomplete proof and the two displaced assertions have been
corrected at their existing owner.

## Final validation

| Assessment | Result |
|---|---|
| Previously closed parent findings retained | 20/20 |
| FIND-003-15A | CLOSED |
| FIND-003-15B | CLOSED — preserved |
| FIND-003-15C | CLOSED — preserved |
| Total parent findings closed | 21/21 |
| New validated findings | 0 |
| Remaining evidence gaps | 0 |
| Lost or weakened assertions remaining | 0 |
| Additional remediation | None |

**Validated disposition: PASS.**

**Retained blocking findings: None.**
