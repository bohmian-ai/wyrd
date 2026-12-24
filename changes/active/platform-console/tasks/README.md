# Platform console delivery after 004

[Approved revision 7](../spec.md) covers one console. These 21 proposed PRs
implement the [finalized design](../design/remaining-tasks.md). IDs 005–011
are superseded references. Their evidence and all earlier verdicts stay in
place. [The design explains the boundaries](../design/remaining-tasks.md#where-a-separate-pr-earns-its-cost).

## Assignments

Each row needs the listed results on `main`. Confirm independent 004 PASS
and the integrated 001–004 result including 003B before any start. Use dependencies to select work regardless of row order. Proposal status grants no delivery authority.

| Task | Inputs | Result |
|---|---|---|
| [012 · Bindings](TASK-012-bindings.md) | 004 | Promote and run versioned bindings |
| [013 · Registry](TASK-013-registry.md) | 012 | Inspect an exact Card and its bindings |
| [014 · Runs](TASK-014-runs.md) | 013 | Compare recorded Runs and current outputs |
| [015 · Guides](TASK-015-guides.md) | 012 | Run the published quickstarts |
| [016 · Destinations](TASK-016-destinations.md) | 012 | Configure and test a destination |
| [017 · Delivery history](TASK-017-delivery-history.md) | 016, 013 | Retry a failed delivery and inspect history |
| [018 · Reviews](TASK-018-reviews.md) | 013 | Connect a Repository and inspect two reviews of one head |
| [019 · Access](TASK-019-access.md) | 012 | Assign scoped access and manage members |
| [020 · Security](TASK-020-security.md) | 004 | Enforce company sign-in and replace workspace credentials |
| [021 · Platform](TASK-021-platform.md) | 004 | Sign in as an operator and provision a workspace |
| [022 · Diagnostics](TASK-022-diagnostics.md) | 021 | Inspect fleet health without workspace evidence |
| [023 · Gateway](TASK-023-gateway.md) | 004 | Inspect Gateway costs and enforce principal budgets |
| [024 · Capture](TASK-024-capture.md) | 023 | Preserve Gateway calls when capture is saturated |
| [025 · Overview](TASK-025-overview.md) | 019, 020, 018, 023, 026 | Reconcile workspace health from authorized sources |
| [026 · Usage](TASK-026-usage.md) | 004 | Reconcile accepted ingress and storage lifetimes |
| [027 · Quotas](TASK-027-quotas.md) | 026, 021 | Change an operator quota without resetting usage |
| [028 · Cleanup](TASK-028-cleanup.md) | 026 | Free eligible storage while over quota |
| [029 · Confirmation](TASK-029-confirmation.md) | 027 | Apply one simulated subscription change exactly once |
| [030 · Plans](TASK-030-plans.md) | 029, 028 | Change plans and reconcile a billing cycle |
| [031 · Recovery](TASK-031-recovery.md) | 030 | Recover from a failed renewal without erasure |
| [032 · Deletion](TASK-032-deletion.md) | 030, 021 | Undo or complete voluntary workspace deletion |

## Dispatch and reuse

- Prioritize **012 and 026**. 021 supplies the operator entry for 027.
  020 and 023 can start from 004. One of the longest chains is
  **026 → 027 → 029 → 030 → 031**. 032 also uses
  021’s provisioning directly. Start 028 after 026 without holding 029 for it.
  030 joins both. Coordinate 031 and 032 where lifecycle records overlap.
- Prioritize **013** when 012 lands. 014, 017 and 018 need
  its exact selection. 016 supplies the destination controls for 017. 015 and 019
  use 012 directly. 025 joins five sources of working controls and links.
  The last of 019, 020 and 023 to integrate runs the combined Board 2582
  case as soon as those inputs coexist. Do not wait for 025.
- Use [repository delivery](../../../spec-driven-development.md#delivery-sequence).
  One writer and one independent reviewer per PR. Confirm landed inputs
  and actual disjoint writes, contracts, checks and fixtures before parallel
  starts. Serialize overlapping router and rail edits, source registrations
  and generated outputs, migration ordering, shared browser fixtures, packet
  edits and shared Cargo targets. Recheck after each merge. Do not start a
  dependent writer against a proposed interface.
- Use 003B’s generated contracts, session-owned query options and Chromium
  launcher. Use 004’s typed search, navigation, charts and measurement
  probes. Each page supplies its own live link and route. Keep Account as
  the Settings entry until 025. Do not spawn separate infrastructure PRs.
- 012 owns declarations, activation, grant vocabulary and snapshots. 019
  consumes the compiler. 016 owns test sends and configuration. 017 uses
  those controls for retries. 013 supplies Card context to Runs and Reviews.
  023 and 026 own the summary reads. 025 only composes them with the eight
  existing reads. 027 owns effective limits, 029 the single provider
  transition and simulator, 030 cycle amounts. No downstream reimplementation.

## Focused checks

Each task’s ordered list covers its delta. Apply DEL-1 and the
[shared requirements](../spec.md#how-to-apply-this-contract) to affected
behavior only. Task metadata lists local obligations. Use
[verification scope](../../../../TESTING.md#which-lane-do-i-run) and
[the assertion rules](../../../../AGENTS.md#testing).

- Use the smallest check exposing the failure. Pure logic uses
  `mise run dev:test -- <package> '<filter>'`. A real database, server,
  provider or browser boundary uses the affected integration case. For
  non-ignored `wyrd-testing` cases use
  `mise run dev:journey -- <target> '<filter>'`. References like
  `server_registry/pg_card_declaration_route` identify target and module.
  For 027 and 029–032, extend the existing
  `server_platform/platform_admin_e2e` policy or lifecycle cases and
  the restored Identity usage path where the browser consumes the result.
  For crate-local Gateway DB cases use the [existing PostgreSQL fixture](../acceptance.md#r--corrections-after-review-01)
  with just the affected library selection. Ignored integration cases require the owning
  launcher with ignored cases included. Fail missing fixtures or empty
  selections. A successful server assertion cannot prove browser behavior.
- **Board** uses `mise run test:board:ui` with `WYRD_UI_BOARD_FILTER`
  where supported. **Identity** uses `mise run test:identity:ui` and
  `WYRD_UI_FILTER` for suites that honor it. Restore the assigned
  [27 browser transfers](../design/remaining-tasks.md#transfer-the-open-browser-cases)
  in the existing suites at first capability. Use the exact task names in
  the table above to resolve transfer owners. Compare each assigned
  [study](../design/delivery-sequence.md#study-coverage) on the real page
  under VIS-1 and AC-1. Old group numbers in the ledger are provenance.
- Extend existing coverage only for a missing observation. Prove common
  logic once. A caller checks its own input, result and refusal. At handoff
  include required affected surface journeys and applicable formatting,
  lint, schema generation, tenancy, docs and boundary checks. Use
  `mise run codegen:check` for contract changes and `mise run ui:check`
  for SPA changes. Reuse valid results and record each covering run once
  under its acceptance item. Keep verdicts outside the candidate.
- For changed reads apply READ-1–3, PERF-1/2, DATA-1 and
  [AC-P/I](../spec.md#evidence). Check visible identities at two sizes,
  statement capture, seeded plans, pruning, independent waves and
  cancellation at the affected owner. Keep positive controls. Account
  for each moved or added hot-path wait against its sanctioned allowance.
  STORE-1 limits durable changes,
  STORE-2 protects promotion. Only the named owner changes persistence.

## Integrated acceptance

After **all 21** merge, use one candidate for
[the four connected journeys](../design/delivery-sequence.md#evidence-that-crosses-workstreams)
and AC-1–6. This is change review. No separate journey or release PR.
Reuse valid focused evidence. Run the required combined checks once,
including the complete browser transfer rerun. Return defects to the owner.

| Journey | What the combined result must prove |
|---|---|
| Developer | AC-1–3. Clean entry through 015’s twelve published examples, exact evidence, saved return, cancellation, tenant isolation and Back. Match actual downloaded artifacts. Retain HTTP, SDK, CLI and headless MCP behavior. |
| Team | AC-3–5. Provision, invite and grant, bind multiple Verifiers, review one head twice, inspect exact evidence and delivery history. Repeat denials for scoped and platform users. Check the combined Board 2582 interaction. |
| Resources | AC-5/6. Reconcile measured usage, quotas, cleanup and hosted transitions against independent amounts in all three modes. At day 90 verify 031 requires review and cannot erase data. After explicit operator approval, recheck payment and holds and exercise 032’s [same removal process](../design/new_style/usage/anniversary-billing.md#approved--erasure-after-operator-approval) without adding a voluntary 30-day window. Check normal browser-free `mise run test:wyrd`, required Chromium CI and isolated `mise run dev:full` with both mocks and no live fallback. |
| Release | DEL-1, RT-1–6 and STORE-2. Apply [the entire release matrix](../design/remaining-tasks.md#delivery-and-acceptance), including supported and refused promotions, distribution inspection, old tabs, TLS, streaming and direct and gateway entry. Use the same immutable image per startup and identity pair. Verify navigation, visual coverage, signed bundles and all retired surfaces. |

The [prior 011 checks](TASK-011-onboarding-release.md) retain the exact
environment and artifact details. No intermediate release or deployment.
