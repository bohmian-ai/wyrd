# TASK-001 inventory contract boundary review

## Subject and coverage

Candidate: a997f3a5a6e539013739f8e8c362852c005b801f.
Cumulative comparison: 5539f1bc5 to a997f3a5a; original task base e262ec5d7.
Approved contract: SPEC-wyrd-ui-refresh revision 3; original task metadata revision 2. No predecessor or prior findings.

This report covers REQ-002's server-owned Card counts and recent registrations and REQ-030's connected contract delivery, plus inventory-specific permissions, tenancy, transport, generated projections and evidence. It does not assess Bifrost SQL or mock fidelity.

Authorities inspected: root AGENTS.md; wyrd-sql and wyrd-sdk-ts AGENTS.md; task-review and UI skills; changes/spec-driven-development.md; agent_docs/index.md, rust.md, maintainer-style.md and agent-surfaces.md; TESTING.md; approved spec and TASK-001 evidence; implementation-plan.md including its decisions and hard rules; architecture/wyrd-design.md Client model and Card inventory/registration sections; architecture/wyrd-security-posture.md Authorization and policy, Tenant and data isolation/Postgres tenant binding, and Audit integrity.

## Boundary trace and positive evidence

The HTTP handler at crates/wyrd/wyrd-server/src/components/cards/routes.rs:422 derives Caller from existing authenticated ingress, calls authorize_card_objects with card.read.inventory and then card_inventory_for. It does not accept a tenant selector. authorize_card_objects at routes.rs:1001 uses effective cards:read object grants and stages the permission audit on the existing Scribe outbox; it does not await an audit write.

card_inventory_for at service.rs:346 opens a TenantConn using caller.data_tenant_id, calls the SQL owner and commits once. The SQL owner at crates/wyrd/wyrd-sql/src/queries/cards/list.rs:150 uses the existing push_card_filters and push_visible at lines 243 and 280. Counts and newest rows both exclude deleted versions and include prereleases; family scopes bind kind/name and version scopes also bind UID. An empty scope matches nothing. The queries rely on forced RLS through TenantConn rather than introducing a manual tenant predicate. No source-level visibility or tenant escape was identified.

The returned recent list is bounded to five and ordered by created_at/card_uid descending in SQL. Counts group in PostgreSQL. Counts and recent registrations use the same filtering owner as list reads. Counts are per version, not per family, which matches the new wire documentation and TASK-001's source oracle. The two SQL statements are in one transaction; no new write, migration or hot-path Bifrost change is introduced by this endpoint.

CardInventoryResponse/CardKindCount are typed serde/schema contracts in wyrd-spec registry/reads.rs:133–159 and re-exported from registry/mod.rs. The schema generator adds the response root, scripts/gen_ts_types.py adds its wire root, and generated TS card-types.ts has both types. The route is mounted through utoipa routes and declares a typed 200/problem response. MCP explicitly refuses this read because the task does not promise MCP inventory, consistent with capability-specific surface selection.

The new internal Postgres test at service.rs:4041 exercises multiple versions, a prerelease, soft deletion, family and exact-version filters, ordering and empty scopes. It invokes card_inventory_for directly with a supplied visibility vector, so it does not exercise the authenticated route's permission extraction. The production Home journey at ui-pages.integration.test.ts:4579 compares the rendered inventory against Cards.list and exercises a cards:read-only principal, so it does exercise the BFF-to-HTTP read with broad Card read. It does not exercise the new endpoint with no cards:read, scoped Card roles, or another tenant.

## Proposed findings for independent validation

### CONTRACT-1 — Inventory capability stops before first-class SDK owners

Classification: MISSING.

Authority: root AGENTS.md Code requires the durable contract in wyrd-spec, behavior in its server owner and projection in each SDK; architecture/wyrd-design.md:334–359 defines the first-class Rust/Python/TypeScript SDK model and single wyrd-client owner; REQ-030 preserves SDK ownership and connects required server contracts to UI/machine consumers; the task's final delivery paragraph requires new durable/client behavior to have the required real journeys.

Locations: crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/node.ts:97–101 adds a raw authenticated GET; crates/shared/wyrd-client/src/cards/reads/mod.rs:1–14 and cards/mod.rs:26–29 expose existing list/artifact reads but no inventory read or response export; Cards::list at cards/handle.rs:499 has no inventory sibling; sdks/wyrd-sdk-ts/wyrd/src/index.ts:2018–2025 has list but no inventory method, and index.ts public type exports omit CardInventoryResponse/CardKindCount; the Python Cards implementation/stub has no inventory projection. The cumulative diff changes none of these SDK handle owners.

Starting condition and trigger: a Rust, Python or TypeScript SDK caller wants the same exact authorized counts and newest registrations that Home obtains from the new server capability.

Expected: the shared Cards client owns the new operation and the first-class SDKs project that capability and response, using the existing client transport/error/authorization boundary.

Actual: only the UI executor can invoke the added operation directly, and only a deep generated TS wire file contains its response types. The SDK caller has no Cards operation for the exact counts, while Home calls the HTTP path through its generic GET fallback. A generated type alone is not a usable first-class projection.

Consequence: TASK-001's new server-owned read is delivered incompletely across the repository's required client boundary. The Home journey cannot establish SDK inventory behavior.

Smallest correction: extend the existing wyrd-client Cards/reads owner and thin Rust/Python/TypeScript projections; export the typed response through each existing package surface; route the UI executor through that shared capability; add focused client-to-server-to-client inventory journeys in shipped first-class surfaces. Preserve the existing wire contract, SQL owner, visibility rules, errors, five-item recent limit and Home presentation. No new MCP tool is required.

### CONTRACT-2 — Inventory authorization/tenant claims lack endpoint journey proof

Classification: EVIDENCE_GAP, not an assertion that source isolation is wrong.

Authority: AGENTS.md Testing requires real SDK to WyrdTestServer plus repository Postgres journeys, including edge/negative flows, and does not allow a unit test to substitute. REQ-002 requires viewer-authorized counts; REQ-030 preserves current authorization. architecture/wyrd-security-posture.md:1014–1019 requires lists/counts to apply visibility before aggregation.

Locations: service.rs:4041–4105 internal Postgres test, routes.rs:422–429 authenticated endpoint, ui-pages.integration.test.ts:4579–4671 Home journey. TASK-001 S01a evidence cites only the internal test and the Home journey for the new inventory read.

Starting conditions and trigger: authenticated callers with a Card family grant, an exact-version grant, no Card read, and an equivalent identity in a second tenant call the inventory operation.

Expected proof: authorized counts/recent contain only readable versions of the caller's tenant; inaccessible versions never affect aggregate counts or recent rows; a caller without Card read gets WYRD_PERMISSION_403_DENIED_RBAC rather than empty success. The required public boundary is exercised.

Actual proof: the internal test passes Some(visible) directly, bypassing route authentication, PermissionSet extraction and audit. It uses one tenant. The browser journey proves an administrator and broad cards:read principal, but neither the negative inventory route nor scoped/multi-tenant inventory behavior. The direct empty-vector test proves SQL filtering, not no-permission refusal. No new endpoint-specific served OpenAPI proof is supplied; the new handler's mounted annotation is source evidence only.

Consequence: acceptance lacks required executable proof of the new aggregate read's security boundary. This is available-but-inadequate supplied evidence, distinct from the review environment's inability to rerun it.

Smallest correction: add focused inventory journeys through the actual authenticated client/server path using existing principals, scoped role and tenant fixtures, checking exact counts/recent and the exact denial code. Add or run the narrow served-OpenAPI contract check for this new mounted operation and its response. Preserve existing SQL/filter behavior; production changes are required only if these tests reveal a defect. These scenarios can accompany CONTRACT-1's SDK projection journeys without duplicate broad suites.

### CONTRACT-3 — New fallible HTTP handler lacks required errors rustdoc

Classification: VIOLATION.

Authority: AGENTS.md Code explicitly requires every new/changed Rust item to document its role/invariants and include an Errors section for fallible items, and states missing rustdoc blocks merge.

Location: crates/wyrd/wyrd-server/src/components/cards/routes.rs:402–425. The new card_inventory_http has one summary sentence followed by attributes and returns Result, without an Errors rustdoc section.

Starting condition and trigger: review/build of the new handler under the repository's mandatory documentation rule.

Expected: the handler documents its fallible authorization and registry read outcomes in rustdoc. Actual: the utoipa response annotation lists protocol responses but there is no required rustdoc Errors section. Consequence: a mandatory merge condition is unmet.

Smallest correction: add the bounded handler rustdoc covering its tenant/caller role and permission/registry failures. No production control-flow change or new test is needed.

## Verification and process limits

No build or test was run by this boundary review. The independent execution attempt reported for the exact new inventory test used the requested shared Cargo target, eight jobs and repository Postgres wrapper, and failed before tests because Docker access to unix:///home/thorrester/.config/colima/default/docker.sock was denied. This does not falsify the implementer's recorded passing internal test, and does not supply its missing endpoint scenarios.

The task explicitly records that the inventory Postgres test was written with implementation rather than RED-first. Preserve this TDD violation separately from behavioral acceptance; do not require fabricated historical RED or production churn to repair it.

Candidate sources were not modified. All proposals require fresh validation before retention; no independent final acceptance verdict is asserted by this specialist report.
