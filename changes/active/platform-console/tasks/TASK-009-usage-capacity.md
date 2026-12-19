---
id: TASK-009
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 5
requirements: [BILL-1, BILL-2, ADM-2, STORE-1, STORE-2, VIS-1, AC-5, AC-6, DATA-1, READ-1, READ-2, READ-3, PERF-1, PERF-2, AC-P, AC-I]
depends_on: [TASK-008]
---

# Measure usage, free space and adjust quota

Use 008’s administrative and platform access. Begin at physical storage confirmation and accepted ingress. Inventory reports current capacity only. Reconstruct historical charges from covered lifetimes. Preserve exact pricing and the existing policy owner. Use [accounting](../design/new_style/usage/accounting-design.md), [anniversary rules](../design/new_style/usage/anniversary-billing.md), [fixture amounts](../design/new_style/usage/pricing-cases.csv) and [delivery matrix](../design/new_style/usage/delivery-plan.md#acceptance-matrix). Test prices never enable or define a commercial installation.

Follow the [task handoff](../acceptance.md#before-starting-a-task) and
[approved requirements](../spec.md). Use the [study assignments](../design/delivery-sequence.md#study-coverage)
and [command key](../acceptance.md#command-key). Record proof in each journey.

Own `spa/features/{usage,capacity}/`. Restore all [three Usage cases](../acceptance.md#browser-assertion-transfer) in `tests/usage.integration.test.ts` through I and `identity_ui_e2e::usage_ui_journey` with 003B’s shared Vitest launcher and accounting fixtures. Use human sessions with explicit usage access and a denied control. Verify exact month changes, exports and unavailable accounting.

## Acceptance in delivery order

### 1. Explain historical usage (BILL-1, STORE-1)

Start with S at `wyrd-testing/tests/bifrost/scribe/usage.rs:2052`. Create a real object after a closed hour, reconcile late, flush and read via SDK. Current capacity increases without historical charge. R at 1918 checks disappearance and partial-hour coverage with zero preceding-hour charges. At 2108 bound positive byte-time independently with the before/after timestamps of acknowledged writes, replacement and deletion. Replay the same interval after publication. In `wyrd-storage/src/recorded.rs` follow `RecordedObjectStore` confirmation, producer incarnation, ordered effect identity and original time through Scribe and `components/storage/{inventory,reconciler}.rs`. Compare `StorageReconciler` output with independent half-open lifetimes per physical key.

Exercise create, replace, shared bytes, unfinished upload, physical deletion, retry, crash, idle coverage, same-time ambiguity and missing origin. Prove old balances plus bounded changes and one coherent tenant/hour revision including zeros. No end-sample multiplication, mixed revisions, gap repair by heartbeat or foreground wait. Confirm 13-month history. Run the 60 GiB minute and 10→50 GiB cases through the writer, Bifrost and report. C6 at `components/usage/service.rs:887,910` isolates arithmetic for storage and the static Free, Individual, Team and Growth cases, including unknown ingress and one byte over. X checks tenant isolation, takeover, restart, late summaries, fixed query count and physical deletion. Y checks operator overrides and scheduled pricing. Keep the two recovery failures in the acceptance record open until resolved. Verify 28–31 day denominators and withheld totals.

### 2. Read a bill against actual accepted traffic (BILL-1/2)

Exercise `crates/vala/vala-bifrost-redux/src/{usage.rs,scribe/claim_publication.rs}` through `components/usage/{projector,service,routes}.rs` and `UsageReports::read`. Replay an accepted delivery through restart and submit identical content independently. Compare source and original acceptance time across plan boundaries. Compaction, internal traffic, queries and cleanup never add ingress.

Run R at 682 and 691 separately. An ambiguous commit without restart must reach the fault even if WAL retirement fails. At 1705 retain the outage observation, recover both tenants, then verify the injection and independent delivery during the outage. In S at lines 419–506 count four report statements at 1 and 50, then check the two independently pruned analytical aggregates. Compare exact bytes and status across HTTP, retained SDK/MCP journeys, `spa/features/usage/` and exported buckets. Local charts/CSV cost zero. Reconcile provisional, unknown, unpriced and measured zero independently.

### 3. Free space or change a quota (BILL-2)

Extend `ObjectInventory` and File actions, `components/tenant_policy/ingress_budget.rs` and `wyrd-sql/src/queries/tenant_policies.rs`. Exercise I and `pg_hosted_files.rs` over 100 items. Apply eligibility before paging, verify one projection and at most one ownership batch. Deny a stale, bound, wrong-tenant or unauthorized deletion by upload ID. Preserve unknown completion until measured.

R at `platform_admin_e2e/tenant_policy.rs:755` raises the operator limit under a tighter workspace rule, rejects a stale revision and repeats real ingress. Delete 2 GiB from 10 GiB while over quota and keep 30 GiB accepted and $20 estimated. In platform Resources race absolute overrides, reread and reconfirm conflict. Check one request and up to three parallel metadata statements. Raise Free from 5 to 8 GiB, keep counters and tighter workspace restriction. Show enforcement lag without overage and preserve unrelated overrides. Recheck across paid upgrades in 010.

Retain E’s `platform_admin_e2e/tenant_policy.rs:1096` proof of policy lookup counts at multiple sizes.

### 4. Inspect workspace health (ADM-2, READ-3)

E at `pg_principal_roles.rs:1918` captures the eight existing HTTP owners before composition. The baseline measured 15 statements in total across separate requests. Depth is inferred from the source awaits. The statement/depth pairs follow. Access counts 2/2, invitations 2/2, providers 1/1, login policy 3/3, deployments 2/2, controls 3/3, expiration 1/1 (inherited policy joins the page) and GitHub 1/1. The composed ceiling including the four report reads is 19 metadata statements. Verify the composed counts at 1 and 50 records and measure depth separately. R confirmed these counts at 1 and 50 people, pending invitations and deployments. Match recipients and deployment names in both Gateway responses. Recheck the other populations after mount cutover. Keep authentication and restricted resolution separate.

Make the read-only Overview the Settings landing page. In B use nonzero costs, multiple ingress sources and older standalone files from the measured inventory. Compare values and attention links with their authorized sources. Refuse each summary separately. Enforce ten product requests in one wave, two Bifrost statements total in parallel and the eight inherited metadata limits plus four report reads. Cold session adds one request and wave. No full report, Gateway panel fan-out or synthetic storage breakdown.

## Completion

An admin reconciles a real Usage report, cleans up eligible data and sees the measured capacity change. A platform operator can raise quota without changing usage or overriding tighter limits. The complete overview meets READ-3. Pass the policy revision, coverage, accepted timestamps and capacity to 010 without requiring hosted authority.
