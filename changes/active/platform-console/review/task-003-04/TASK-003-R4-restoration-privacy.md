---
id: TASK-003-R4-restoration-privacy
kind: remediation
status: ready
review_id: task-003-04
spec: SPEC-platform-console
spec_revision: 4
original_task: TASK-003
prior_remediation: TASK-003-R3-spa-shell
base: 843fad2544f2a46d2985239cdc0ee0a676304418
prior_candidate: c210dfc68e29b97d0b12642c266b8c74b2f56659
reviewed_candidate: 9bb93f100b0aa4356667f95c29328be6d3e47844
tested_revision: 0f900a8ff59864c783c35375f8d3ee8fd04c8dc3
findings:
  - FIND-003-15
---

# Complete protected restoration privacy evidence

Close the remaining part A of FIND-003-15.

Preserve the twenty closed finding dispositions and the accepted parts B and C of FIND-003-15.

The approved behavior is settled under revision 4 RT-4, READ-2, PERF-1, AC-1 and original TASK-003 §2.

Use `review/task-003-04/findings-validation.md` as the canonical diagnosis.

## Correction boundary

Extend the existing browser journey in:

    crates/wyrd/wyrd-server/wyrd-ui/app/lib/account.integration.test.ts

The owning case begins at the reviewed candidate's line 1054.

    Delayed identity transitions cancel real server reads, preserve source tabs, recover Back retry, and evict only refused resource

Reuse its existing browser context, protected Account fixture, selected-session interception, document-start observation and populated persisted-page scenario.

The relevant production consumer is:

    crates/wyrd/wyrd-server/wyrd-ui/spa/routes/tenant/TenantLayout.tsx

The reviewed source distinguishes initial session loading from reconciliation with an existing authenticated session.

The correction concerns verification. Change production behavior only if the corrected observations demonstrate a concrete defect.

## 1. Preserve privacy observation through genuine confirmation

**FIND-003-15A · RT-4, AC-1, TASK-003 §2**

### Diagnosed gap

At the reviewed candidate's `account.integration.test.ts:1175–1180,1217–1225`, the route handler holds the outbound manual retry before sending it to Rust.

The test checks the reveal collection and disconnects its observer before releasing the request.

The session response arrives afterward.

A private reveal while the request remains outstanding can escape detection.

### Required correction

Retain the existing cold-document history restoration and the document-start observer.

Keep observation active through the successful selected-session confirmation boundary.

Establish an observable ordering between the final private-content check and delivery of the genuine successful response.

Use the existing interception or document-start observation mechanism.

One acceptable implementation observes completion of the matching selected-session fetch inside the browser, samples the private DOM and freezes the reveal record before exposing the successful response to the SPA.

Another acceptable implementation obtains the genuine Rust response while delivery remains held, validates the response, inspects the complete pre-delivery observation and forwards the unchanged response.

Equivalent mechanisms are acceptable when they preserve genuine Rust execution and the same ordering.

Do not introduce a synthetic successful session response.

Do not rely exclusively on a Playwright-side check after `waitForResponse` if a legitimate authenticated render can occur before the check.

### Closure observations

1. Start with authenticated Account in workspace A.
2. Install the privacy observer before the restored document starts.
3. Navigate to `/` and restore Account using browser Back.
4. Establish the expected Account pathname and actual `back_forward` navigation.
5. Hold the selected-session check before restoration can complete.
6. Observe `Checking session`, zero profile elements and an empty private reveal record.
7. Return the existing transient failures through exhaustion.
8. Establish Retry visibility, the existing attempt count and absence of private content.
9. Trigger manual Retry and hold successful confirmation.
10. Establish absence of private content while confirmation is outstanding.
11. Obtain the genuine matching Rust HTTP 200.
12. Establish that the observation remained active through the confirmation boundary and that no earlier private reveal occurred.
13. Allow authenticated rendering and observe the expected workspace A profile.

The observation must remain sensitive to the existing protected markers.

- Profile content.
- Credential rows.
- Recent content.
- Private username.

Preserve the existing positive recovery assertion.

A test that disconnects observation before successful confirmation must fail the corrected observation.

## 2. Restore the populated persisted-page assertions

**FIND-003-15A · RT-4, AC-1, prior assertion preservation**

### Diagnosed gap

The previous candidate at `c210dfc68e29b97d0b12642c266b8c74b2f56659` required two observations in the populated persisted-page scenario.

| Previous location | Required observation |
|---|---|
| `account.integration.test.ts:1082` | `Checking session` while populated reconciliation is held. |
| `account.integration.test.ts:1086` | Zero profile elements after unavailable reconciliation exhausts its attempts. |

The reviewed R3 candidate retains these observations only in the cold-document scenario.

Its separate populated persisted-page scenario at `account.integration.test.ts:1251–1261` checks profile absence during the first hold, then Retry visibility, attempt count and successful recovery.

A populated profile appearing alongside Retry can pass.

### Required correction

Restore both observations in the existing populated synthetic `pageshow` scenario.

Preserve its distinct authenticated starting state and controller version-zero regression.

Keep the cold-document observations as well.

### Closure observations

1. Establish the populated authenticated Account profile before triggering reconciliation.
2. Retain the existing synthetic `PageTransitionEvent` with `persisted: true`.
3. Hold the first selected-session check.
4. Establish zero profile elements and visible `Checking session`.
5. Release the existing transient failure sequence.
6. Wait for Retry and establish the existing exhausted attempt count.
7. Establish zero profile elements before initiating manual recovery.
8. Restore genuine selected-session availability.
9. Trigger manual Retry.
10. Observe the original authenticated profile again.

The assertions must fail if cached profile content reappears while the unavailable state is displayed.

The existing manual recovery proof under FIND-003-10 remains required.

## Preserved behavior

Retain all accepted observations within the affected journey.

- Real workspace switching with cancellation of held reads.
- Independent workspace state and unsaved drafts.
- Ordinary Home behavior.
- Cold-document history restoration.
- Version-zero persisted-page recovery.
- Populated resource refusal and selective eviction.
- Confirmed same-user relogin cancellation.
- Replacement marker rendering and warm cache reuse.
- Empty Recent after replacement.
- Sibling logout and confirmed expiry behavior.

Retain the accepted evidence for all other findings.

The correction must not weaken the existing browser recorder, fixture requirements, SQL measurement, invitation assertions, visual evidence or default launcher behavior.

## Verification

Run the affected UI verification owner.

    CI=true mise run ui:check

Run the focused Rust-origin Chromium journey through the existing managed launcher.

    WYRD_UI_BOARD_SUITE=account \
    WYRD_UI_BOARD_FILTER='^Delayed identity transitions' \
    mise run test:board:ui

This selection uses the explicit Account suite and the existing browser test name filter.

Establish the following execution results.

- The Rust `identity_ui_e2e::board_ui_journey` wrapper runs.
- The intended Account Chromium case is selected and executes.
- The genuine cold-document restoration reaches successful confirmation.
- Both restored populated assertions execute.
- Existing refusal, relogin, switching and sibling lifecycle observations in the same case remain successful.
- The focused browser case and Rust wrapper pass.

Run the scoped whitespace check.

    mise exec -- git diff --check -- crates/ scripts/ mise.toml

If the correction unexpectedly requires a production change, run the additional narrow checks owned by the affected production boundary and record the demonstrated defect.

The complete unfiltered Board suite is unnecessary for this browser assertion correction while the launcher and fixture boundaries remain unchanged.

Carry forward accepted R3 evidence for unchanged SQL, build, provider, visual, launcher and unrelated browser behavior.

## Evidence and handoff

Append a bounded R4 verification record to:

    changes/active/platform-console/tasks/TASK-003-spa-shell.md

Include the following.

- Immutable tested source revision.
- Matching source objects for the submitted evidence candidate.
- Exact executed commands and selected case.
- Browser and Rust wrapper execution counts and outcomes.
- Location and ordering of the successful confirmation observation.
- Location of both restored populated assertions.
- Confirmation that the private reveal record remained empty through the genuine successful confirmation boundary.
- Confirmation that the previously credited recovery and delayed identity observations remain exercised.

Keep private usernames, invitation codes, session identifiers and credential values out of recorded diagnostics.

Submit one immutable corrected candidate against `9bb93f100b0aa4356667f95c29328be6d3e47844`.

Retain cumulative context from `843fad2544f2a46d2985239cdc0ee0a676304418`.

## Exclusions

- No TASK-003B cutover.
- No TASK-004 Verify, analytical or populated Recent implementation.
- No repair or suppression of the two deferred Board cases.
- No new authentication protocol.
- No session generation field or second freshness owner.
- No new persistent cache.
- No mandatory native BFCache execution.
- No additional production instrumentation without a demonstrated need.
- No migration or benchmark.
- No reopening of accepted FIND-003-15B or FIND-003-15C evidence without a concrete affected dependency.
- No replacement of previously accepted assertions with weaker observations.

## Completion

FIND-003-15A closes when the corrected immutable candidate demonstrates continuous restoration privacy through genuine confirmation and restores both populated persisted-page assertions.

All twenty closed finding dispositions and the accepted portions of FIND-003-15 must retain their applicable evidence.

Return the corrected candidate for independent closure review.

PASS remains the TASK-003 completion gate.
