# TASK-005 domain review

Subject: detached candidate 6799e991c91c12fe5e509debd7c5b9ce0f671e55, direct cumulative diff from 48fe50d43. No integrated task predecessor. Approved specification revision 4. Reviewed source remained immutable.

Scope: server-side metadata independence, provider usage and timing, catalog pricing and pinned enforcement, quota/status provenance, persistent catalog isolation, failure/recovery paths, and added or moved foreground waits. Public projection completeness and exact mock comparison are assigned elsewhere.

Authority read: AGENTS.md; crates/wyrd/wyrd-sql/AGENTS.md; agent_docs/index.md, rust.md and maintainer-style.md; specification REQ-017 through REQ-019 and REQ-030; task S01a through S03d and S04b; implementation-plan.md; owning Gateway pricing/status and capture sections of architecture/wyrd-design.md, protected table section of architecture/bifrost-design.md and catalog trust boundary in architecture/wyrd-security-posture.md. Revised external review skill, TESTING.md, changes/implementation-execution.md and changes/spec-driven-development.md were used. Historical per-scenario RED order and benchmark demands were not applied.

## Navigation and source-backed coverage

- GatewayInvocation::govern/admit_call obtains the tenant snapshot and active catalog, then the GatewayLedger admits against in-memory usage. CallTask settles buffered/streamed execution, builds CallFacts from the accounting entries, and stages CallCapture on the existing Scribe outbox. Metadata-only calls reserve no payload slot. Failed payload resolution/persistence strips payloads and references while retaining metadata.
- CallCapture carries one logical row plus bounded attempt summaries; logical totals come from CallAccounted, and attempt values are nested detail rather than added again. Adapter subset translation and PricedModel::cost subtract independently priced subsets from their parent; Anthropic input totals include cache input before subset subtraction, and Google output totals include reasoning before subset accounting. No tenant/model labels were added to fleet metrics.
- GatewayPriceCatalogs validates bounded background fetches and retains last good on failure. PriceBook chooses effective tenant prices before catalog rates. Snapshot-held enforcement prices remain pinned while the active analytics catalog changes; Accounted records a distinct enforcement valuation only where it differs. Unpriceable budget-covered routes are rejected before dispatch.
- GatewayAdministration::status authorizes gateway:read, loads the tenant snapshot, and reads catalog, prices, per-tenant quota usage, replica cooldown and recorder state from their existing owners. No provider call or catalog HTTP fetch is performed by status. Consumption is labelled approximate and includes its refresh time; absent shared usage remains null.
- The platform catalog table contains deployment-wide public reference data. It has forced RLS and an operator-session policy. Production functions take OperatorPool; tenant policy remains in TenantConn-governed configuration. The new SQL test exercises deduplication, latest revision, pinned readback, malformed revision and tenant isolation, subject to DOMAIN-2.
- Supplied Rust pricing journey actually reads back gateway.calls and status, checking future analytics activation, unchanged old provenance, budget pinning through catalog refresh and explicit policy update, tenant overrides and budgeted/unbudgeted unpriced behavior. The status journey asserts real capture-disabled success and 429 refusal rows and checks limit, consumption, remaining, reset, approximation and staged count. These are credible connected assertions for their exercised cases. Catalog refresh failure is asserted against a local HTTP mock. Existing server tests retain capture error, slot and usage-cache recovery coverage. Findings below identify uncovered or incorrect variants rather than invalidating all of these assertions.

## Foreground wait audit

| Path added or moved | Actual wait | Governing disposition |
|---|---|---|
| Metadata-only invocation | Payload-slot reservation removed; stage is synchronous queue admission with no persistence acknowledgement | REQ-017 satisfied structurally |
| Payload invocation/capture | Existing payload reservation remains; object resolution, put and verification occur after answer, bounded by call deadline | Existing capture owner preserved; these waits are not added for metadata alone |
| Refusal recording | Inline projection plus unreserved outbox staging; no database, Vault, storage or Scribe acknowledgement | REQ-017 compatible, subject to DOMAIN-1 exclusions |
| Warm call pricing/admission/settlement | Active catalog and snapshot-held enforcement revision read from memory; pricing and quota accounting are in memory | REQ-019 and existing Gateway ownership preserved |
| Cold or invalidated tenant snapshot | Existing tenant gateway_snapshot query and commit, then an added operator-pool catalog SELECT when the pinned revision is neither active nor held; catalog bytes are parsed before snapshot publication | service.rs:1192-1197 to catalog.rs:121-153. This is part of the approved persisted pinned-revision snapshot behavior; it is explicitly recorded here, not hidden as a warm-path memory read. No pricing HTTP fetch occurs on request paths. |
| Catalog refresh and replica adoption | HTTP fetch, catalog INSERT/UPDATE, latest-catalog SELECT | Background Gateway refresh worker only |
| Status | Permission decision and cached/same cold snapshot path, then owner-memory reads | REQ-018 status behavior; no provider wait |

No added lock spans an await in the catalog owner. The price catalog HTTP client is shared rather than rebuilt per request. Existing permission, attribution, secret preparation, and usage persistence paths remain with their owners. No benchmark was requested or run.

## Proposed blocking findings

### DOMAIN-1 — INCORRECT: unhealthy enforcement refusals disappear from metadata

Authority: REQ-017 requires authenticated policy refusals; REQ-018 preserves unhealthy-policy refusal. Location: crates/wyrd/wyrd-server/src/components/gateway/invocation.rs:1355-1357.

Starting state: an authenticated caller, warm tenant snapshot, and a covering configured quota or budget. Its usage view is missing, older than STALE_AFTER, or pending persistence is full. Trigger: invoke a covered call.

Expected: keep the existing retryable 503 and zero provider dispatch, but attempt one bounded metadata row for that authenticated policy refusal. Recording failure must remain separately visible without changing the refusal.

Actual: GatewayUsage::admit returns ServiceUnavailable via refused at usage.rs:766-770 for unusable enforcement state (usage.rs:366-382). GatewayLedger::admit propagates that error at ledger.rs:536-539. GatewayInvocation::govern invokes record_refusal, whose blanket ServiceUnavailable return skips the row and recording counters even with a warm snapshot. Its comment exempts drain/cold-snapshot errors, but its condition also exempts this actual policy refusal. The tenant cannot see the calls refused during an unhealthy quota period in gateway.calls.

Evidence: direct caller-to-result source trace above. Existing usage-cache recovery tests exercise 503s but do not assert their new metadata; the new status journey exercises 429, so it does not falsify this path.

Smallest correction: distinguish a covered enforcement refusal from pre-admission drain/cold-snapshot unavailability at the invocation/refusal owner. Preserve existing 503, no dispatch, no quota charge and nonblocking metadata staging. Add focused connected proof for the warm-snapshot unhealthy-state refusal, asserting its stable code, refused=true, zero attempts and no payload in Bifrost, while retaining recovery behavior.

### DOMAIN-2 — VIOLATION: mandatory catalog integration proof silently skips

Authority: crates/wyrd/wyrd-sql/AGENTS.md Tests requires SQL tests never silently skip because an environment variable is absent; AGENTS.md prohibits circumventing gates. Location: crates/wyrd/wyrd-sql/tests/integration/pg_gateway_prices.rs:11-13 and 27-29.

Starting state: the catalog integration test is selected without WYRD_DATABASE_URL. Trigger: execute the selected test.

Expected: the repository fixture either runs the durable test or reports a setup failure. Actual: database_url returns None and the test immediately returns success before PgFixture starts. Thus a green selection can contain no catalog persistence or tenant-isolation proof.

Evidence: the new early return is explicit source and independent of Docker availability in this review. A correctly configured supplied execution can still be valid; the test's false-success path remains a mandatory-gate violation.

Smallest correction: remove the environment-presence success guard and use the existing PgFixture failure behavior through the repository Postgres wrapper. Do not introduce alternate skip mechanics. Run the exact selected SQL test with the managed environment; an unavailable environment must fail setup rather than report a passing test.

## Supporting coverage observation — S01c connected saturation-and-health proof

This supports the primary report’s S01c evidence-gap proposal and carries no separate finding ID. Authority: REQ-017, specification acceptance row REQ-017–019, TASK-005 S01c, and AGENTS.md journey proof requirements. Locations: task S01c proof; outbox.rs::large_items_shed_on_bytes_before_items; recorder.rs::recording_counts_are_per_tenant; pg_invocation_tests.rs:3927-3938.

Starting state: successful capture-disabled provider calls while the metadata sink/outbox is saturated or fails. Trigger: execute calls and read the tenant's status/recording health through the real producer path.

Expected proof: calls finish successfully without waiting for recording; actual lost rows increment the correct tenant's health, distinct from staged/delivered facts, and another tenant is unaffected.

Available proof: the outbox unit test asserts stage returns false on byte saturation. The recorder unit test manually invokes staged/dropped methods. The server test with no reachable Scribe asserts a successful response, but never asserts recording loss/health; it does not drive outbox saturation. None asserts that a real saturated Gateway producer carries stage failure into the status owner while preserving successful calls. Source inspection supports the intended wiring but is not executable proof of this required connected runtime claim.

Smallest correction: add or extend one focused existing Gateway server/SDK journey using the existing outbox/Scribe fixture so actual queue saturation or supported recording failure occurs while calls succeed. Assert completion, metadata staging/loss accounting and tenant separation through the existing status owner. Production edits are unnecessary unless that proof exposes a defect. Do not add benchmarks, synthetic host load, new pipelines, or broaden into invoice durability.

## Verification limits

No production source or tests were changed. No Cargo or Postgres execution was run by this boundary review. The shared review environment cannot access the Docker socket, and supplied implementer execution is used together with independent assertion/source inspection; this setup limit is not a product finding. Reported task evidence is associated with implementation candidate b7a41d7be; the primary review must reconcile later cumulative changes with final-candidate verification. Required proof is assessed without demanding historical RED order.
