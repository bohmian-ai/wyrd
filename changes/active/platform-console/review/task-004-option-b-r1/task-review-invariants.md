## TASK-004 Option B · Invariant review

**FIX_REQUIRED** — Seven findings from static inspection. No builds or tests run.

### Audited files and invariants passed

All 14 requested files were inspected.

| Area | Checks passed |
|---|---|
| Session | Login redirect guards, client replacement, cancellation, Recent clearing, credential-free logout broadcasts and restored-page visibility gating. |
| Investigation | Fresh page-one population fetch from paged Live, commit-bound zoom changes, hover/focus/scroll holds, distinct arrival counting and rejected-candidate row retention. |
| Saved assets | Canonical dashboard execution identity excludes layout, immutable revision writes preserve older entries, conflicts retain edits, Home selection retry avoids duplicate creation. |
| Execution | Server-selected review findings gate feedback, exact publication producer coordinates are retained, and shared graph stubs preserve semantic edge labels. |
| Facets | Field-specific cache identities, self-exclusion, independent failures, continuation and shared transport cancellation. |

### Findings

#### 1. MAJOR — Workbench range changes bypass Router

`features/query/QueryPage.tsx:185–216,668–671`

Both presets and brushing update `setKept` exclusively. The URL retains the previous bounds, so reload restores a different investigation.

**Violates** SLICE-3 and UI architecture investigation-link ownership.

**Fix** — Navigate with updated absolute bounds on ordinary routes, preserving the target and parameters. Keep opaque short-link overrides local.

#### 2. MAJOR — Dashboard Reset can restore the brushed range itself

`features/dashboards/DashboardPage.tsx:181–186,212–215,374–377,521–525`

The first brush replaces URL bounds without saving the original range as `choice.base`. After navigation, `initialRange` resolves to the brushed bounds. Reset removes the brush and falls back to those same bounds.

**Violates** SLICE-2/3 range restoration.

**Fix** — Capture the displayed base range before the first brush. Restore that captured range when the stack empties.

#### 3. MAJOR — Shared dashboard conflict recovery cannot select latest

`features/dashboards/DashboardPage.tsx:83–98,306–313`

`reloadLatest()` calls `onMoveTo(null)`, but `savedFromShare ?? shortLinkOverride.revision` immediately resolves that `null` back to the original pinned revision. The user discards edits without reaching latest.

**Violates** SLICE-2 explicit conflict recovery.

**Fix** — Distinguish an unset override from an explicit latest selection using `undefined` and `null`.

#### 4. MAJOR — Late dashboard saves can override history navigation

`features/dashboards/DashboardPage.tsx:91,286–295`

`DashboardView` is keyed by dashboard ID, excluding revision. A save initiated on revision A can complete after navigation to another revision of the same dashboard. Its mounted success callback clears edits and navigates to the saved revision.

**Violates** SLICE-2 initiating-target ownership.

**Fix** — Bind completion to the initiating dashboard and route revision. Ignore obsolete presentation changes while preserving equivalent execution observers.

#### 5. MAJOR — Rejected candidates abandon outstanding support reads

`lib/investigation.ts:1074–1087`

On population failure, the catch block clears `candidateWork.current` without cancelling pending support queries. Subsequent editing, navigation or unmount cannot cancel those reads through `cancelCandidate()`.

**Violates** SLICE-3 obsolete candidate cancellation.

**Fix** — Cancel the candidate’s inactive support keys before releasing its ownership. Preserve independently observed queries.

#### 6. MAJOR — Authored chart clipping occurs after series selection

`components/Charts.tsx:349–350,426–428,506–522`

`authoredPlot` adds out-of-range rows to series. `drawnPoints` clips marks later, after `hasSamples` and `MAX_SERIES` selection. Out-of-range groups can consume the series limit and suppress visible in-range groups. An entirely out-of-range result can also produce an empty plot with a populated legend.

**Violates** SLICE-4 explicit range interpretation.

**Fix** — Exclude samples outside `[from, to)` before creating authored series when explicit bounds exist.

#### 7. MAJOR — Product-read authentication expiry lacks session teardown

`lib/query.ts:50–62`, `lib/http.ts:184–195`, `routes/tenant/TenantLayout.tsx:168–178,214–219`

The shared query error boundary handles only `refused`. HTTP propagates authentication errors, while TenantLayout explicitly handles expiry only for session and profile queries. Within the inspected files, an analytical 401 can leave protected cached content and Recent available.

**Violates** SLICE-3 and UI architecture identity lifecycle.

**Fix** — Route confirmed authentication expiry from protected queries through the existing session-owned teardown and redirect path. Preserve resource-specific refusal handling.

### Verification limits

This is a source-level specialist review. Cross-tab behavior, complete tenant isolation, browser history transitions and request counts remain runtime-unverified.