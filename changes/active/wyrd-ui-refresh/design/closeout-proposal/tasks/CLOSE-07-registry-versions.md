---
id: CLOSE-07
spec: SPEC-wyrd-ui-refresh
status: proposed
depends_on: [CLOSE-06]
---

# Semantic version pages and predecessor

## Outcome and scope

Card detail version list, Prompt comparison predecessor, Home latest-family listing input. Registry inventory cursor remains the core cursor implementation.

This is a draft, not implementation authorization. P1 explicitly approves generated key function, additive migration/index and HTTP/UI ordering contract before implementation. No TASK-001 code is adopted.

## Existing owners and connected flow

Use findings-disposition.md's verified core owners and literal SQL below. Inputs are the authenticated viewer, explicit range/cut, exact Card/provider identity and bounded cursor. Outputs are independently loaded typed panel rows. Source authorization runs before source IO and filtering precedes pagination. No viewer query substitutes SYSTEM. Retain existing timeout/cancellation and stable problem responses.

## Ownership and dependencies

One implementer works in the core wyrd-ui-refresh checkout on change/wyrd-ui-refresh, one task at a time. You are not alone in the codebase: preserve other edits and adapt to them. Do not create or use per-task worktrees. Do not merge/finish an old branch, reset/stash/checkout, change Git identity, commit or push. The preceding task dependency includes sequential scheduling; proposal.md, Implementation order states the shared-file/domain dependency. Do not launch review; return the candidate to the maintainer.

## Mock panels and reference

Card detail version list, Prompt comparison predecessor, Home latest-family listing input. Registry inventory cursor remains the core cursor implementation.

Reference: changes/active/wyrd-ui-refresh/design/mock and, for Verify/PR/execution, changes/active/verification-workflow-ui/design/mock. Preserve recorded deviations in implementation-plan.md, Maintainer rulings. A new deviation or schema/engine/contract/harness addition requires maintainer approval first. All source locations in this task are on change/wyrd-ui-refresh at the initial bce7e1c5a unless a salvage branch is named.

## Final panel SQL and code

### V1 — Latest visible stable Service families

```sql
SELECT card_uid,kind,name,version,created_at,spec ->> 'description' AS description
FROM (SELECT DISTINCT ON (name) card_uid,kind,name,version,created_at,spec,version_major,version_minor,version_patch
      FROM wyrd.cards WHERE kind = 'Service' AND status NOT IN ('deleted','failed','expired') AND NOT version_is_prerelease
      ORDER BY name,version_major DESC,version_minor DESC,version_patch DESC,card_uid DESC) latest
ORDER BY created_at DESC,card_uid DESC LIMIT 13;
```

Insert existing push_visible before DISTINCT ON, never after LIMIT. The same live/stable/visible predicate supplies SELECT count(DISTINCT name) FROM wyrd.cards for the family scalar. For continuation apply the outer created_at/card_uid cursor. Index-only matching-range work is legitimate for exact counts; do not claim a count can read only 13 rows.

### V2 — One semantic version page

```sql
SELECT card_uid,kind,name,version,created_at
FROM wyrd.cards WHERE kind = $1 AND name = $2 AND status NOT IN ('deleted','failed','expired')
AND ($3::bytea IS NULL OR (version_precedence,card_uid) < ($3,$4::uuid))
ORDER BY version_precedence DESC,card_uid DESC LIMIT 51;
```

version_precedence is PROPOSED, not a core column. P1 approval is required. Add visibility before cursor. Key algorithm: encode numeric major/minor/patch as order-preserving unsigned fixed-width bytes; append 0x02 for stable or 0x01 for prerelease. Each prerelease identifier: numeric tag 0x01 + fixed-width digit-length + digits; nonnumeric tag 0x02 + ASCII bytes + NUL. End identifier-list with 0x00; ignore build metadata. Lexicographic byte ordering then implements numeric identifiers before text and shorter equal-prefix lists first. Registry writer derives this from the already validated version with one shared implementation; additive migration backfills all rows and prevents inconsistent writes. Use generated stored version_precedence bytea from proposed immutable wyrd.semver_precedence(version). This function is new migration-owned code, not an existing SQL function. Do not maintain independently mutable version/key values. Proposed index: (data_tenant_id,kind,name,version_precedence DESC,card_uid DESC), partial live predicate. Verify against semver crate comparisons, numeric prerelease 2/10, stable/prerelease, prefixes and metadata ties. No per-family prerelease scan.

### V3 — Strict semantic predecessor

```sql
SELECT card_uid,kind,name,version FROM wyrd.cards WHERE kind = $1 AND name = $2 AND status NOT IN ('deleted','failed','expired') AND version_precedence < $3::bytea ORDER BY version_precedence DESC,card_uid DESC LIMIT 1;
```

Same proposed key and visibility. Different builds at equal precedence are not predecessors. Default candidate cursor never crosses a scope/filter change.

## Exact deletions and tests to rewrite

| ID | Exact core boundary | Replacement/owner |
|---|---|---|
| X05 | L/cards.ts:53-55 VERSION_PAGES, readVersions :75-94 multi-page preload and sort; Prompt compare fallback that searches that capped list. | V2/V3 single-page semantic owner, CLOSE-07. Preserve SHARED per-load memo and inventory cursor at :124-145. |

Use existing cards list/Prompt comparison tests for numeric/prerelease/build metadata precedence, continuation and scoped visibility. Test shared ordering once at SQL owner; caller tests only page use and no replay.

Delete the capped-list predecessor selection in L/cards.ts:430-435; use V3. Keep an explicit otherVersion exact read. Remove local compareVersions only after its last legitimate caller is gone.

## Named branch salvage

None. In particular, no TASK-001 branch hunk enters core. The previous task may already supply shared kept behavior.

## Ordered acceptance and execution evidence

Implement cohesive behavior, then record actual focused commands/results and candidate identity here. Do not manufacture RED from environment or build failures. Use existing runners and StatementCapture. Scenarios define coverage, not a forced order or a new framework.

1. Open every named panel through its real HTTP/UI consumer and compare content, order, labels, links and interactions with the reference. Empty, loading, denied, unavailable and failed sources remain distinct. No count derived from a capped display list is labeled complete.
2. At 1 and 50 displayed rows (and the existing larger retained fixtures where applicable), assert the fixed data-statement budget in findings-disposition.md, Budget ledger. Capture total HTTP, PostgreSQL data/control/permission statements, Bifrost statements and dependent waves including shared layouts. No per-row reads; opening a continuation issues only that page, never page-one-through-N replay.
3. Seed multi-day Bifrost published plus live data and run EXPLAIN/EXPLAIN ANALYZE for each changed read shape. Show real time-partition and stamped-dimension/identity file pruning. Identity-only P10 reads explicitly demonstrate Bloom/file pruning and explain why time pruning is unavailable; do not invent timestamp windows. Do not require absence of a Bifrost sort.
4. For each changed PostgreSQL read, EXPLAIN at the large fixture proves the intended existing/proposed identity, latest, primary, listing or binding index. No per-row correlated lookup/count subplans. Mark a storage type N/A only when no read of that storage changes; counts over a matching range are distinguished from scanning unrelated rows.
5. Run as both a user and service account with scoped grants. Authorized panels expose only allowed tenant/parent/source rows. Without the needed grant the panel refuses and exposes no counts/identities from that source. A mixed-source derived query must authorize every source; independent authorized panels remain usable.
6. Re-run Open in Query on the exact producing SQL/binds and compare the displayed dataset. Browser only formats/layouts rows, never changes their measured population or mathematical values.

## Verification and handoff

Future execution only; none is claimed in this draft. Discover the owning mise task/selector before running the focused test. UI source changes require mise run ui:check; schema/generated contract changes also require mise run codegen:check. Use the narrow relevant Rust/PostgreSQL/Bifrost lane during implementation, not gate per scenario. No benchmark, new harness, ignored/weakened test or synthetic host load. Full aggregate and journey evidence is collected once in CLOSE-16.

Return implemented with exact behavior/verification evidence and limitations. Maintainer initiates review. Findings first compare the mock and plainness, name the user-visible defect or growing budget, and state the plain fix. After two FIX_REQUIRED rounds stop and escalate; do not automatically generate a third remediation or alter approved design.
