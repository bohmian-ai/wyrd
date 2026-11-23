---
id: TASK-003-R1
kind: remediation
status: ready
spec: SPEC-verification-agent-evidence-context
spec_revision: 6
original_task: TASK-003
findings: [FIND-TASK-003-1, FIND-TASK-003-2, FIND-TASK-003-3, FIND-TASK-003-4, FIND-TASK-003-5, FIND-TASK-003-6, FIND-TASK-003-7, FIND-TASK-003-8, FIND-TASK-003-9]
---

# Preserve tracking integrity through recording, search and public consumers

A scientist must be able to find every eligible recorded trial, continue a query on its selected Experiment, and trust that successful recording means every part was accepted. Invalid local inputs must fail at the logging call without poisoning otherwise valid records. Complete the approved Rust interface and correct the bounded public-contract mismatches while preserving the working journeys.

## Subject and diagnosed gaps

Approved authority: [spec revision 6](../../spec.md), assigned REQ-001–005, REQ-007, REQ-009 and public/read appendices. Original task: [TASK-003](../../tasks/TASK-003-experiment-tracking-core.md). Reviewed base `9ab076082308055da7bba61f51460350adfdb175`, candidate `c1119d57e2fa4e722e08f0fe4c9d801157722bba`; cumulative review range is their three-dot diff. [Validated findings](findings-validation.md) hold exact source traces and independently validated evidence. [Verdict](verdict.md) and [execution evidence](verification.md) preserve the first-round acceptance context.

| Finding | Diagnosed gap and existing obligation | Correction owner / affected consumers |
|---|---|---|
| FIND-TASK-003-1 | Search limits newest starts to 1,000 before filtering/ranking; an older-only match or winning result disappears, with false page exhaustion. REQ-007 requires bounded pages over eligible history. | Existing Tracking search/query owners and registration candidate selection; shared reads on Rust, HTTP, MCP and CLI |
| FIND-TASK-003-2 | Named cursor stores unresolved query digest/last UUID and resolves latest Experiment again; publishing V2 interrupts V1 continuation. REQ-007 retains selected exact identity. | Existing search cursor/resolution and permission checks; every search consumer |
| FIND-TASK-003-3 | `.find()` chooses one metric context before testing its value; another matching series cannot satisfy an unqualified predicate. Public appendix requires any-context matching. | Existing predicate projection/selection; all search consumers |
| FIND-TASK-003-4 | Client accepts unassociated metric contexts and empty/oversized descriptions into its bounded queue; server later refuses the mixed batch and valid queued data cannot drain. REQ-003/004/005 require validation before enqueueing. | Shared Rust recording handle/common validation; start/resume association knowledge; downstream language wrappers inherit behavior |
| FIND-TASK-003-5 | Context membership and exact query resolver ignore a supplied contradictory UID, rewriting it to another identity. REQ-003/007 require exact references. | Existing context/resolution owner; reuse consistency already enforced by `linked`; all recording/query consumers |
| FIND-TASK-003-6 | A multirow FencedRows operation shares one waiter across split streams; first success consumes it even when a later stream fails. REQ-002/005/009 require explicit drain failure and retained accepted history. | Existing Scribe outbox acknowledgement accounting and Tracking handoff; preserve other fence users and nonblocking audit |
| FIND-TASK-003-7 | Missing `client.experiments()`, handle run_name/status, and borrowed typed plural input support. Literal core Rust appendix is task-owned. | Existing WyrdClient/Experiments/ExperimentRun and Rust SDK projection; no new facade |
| FIND-TASK-003-8 | Tracking OpenAPI omits actual 400 closed-shape refusal; terminal-end error docs contradict same-status success/status conflict. Required served-contract proof is absent. | Existing HTTP annotations/OpenAPI suite, MCP/client descriptions, CLI reference and generated machine-readable docs |
| FIND-TASK-003-9 | New CLI module adds redundant forbidden `#[path]`. TESTING requires native resolution. | Delete only the new redundant attribute in existing CLI target registration |

## Correction boundary and preserved behavior

Reuse current registration, Bifrost history, server Tracking service, shared client, outbox, and adapters. Keep resource use bounded while covering the whole eligible search history; do not substitute a new undocumented cap or unbounded in-memory collection. Preserve cursor query checking and tenant/object authorization while binding exact Experiment identity. Change predicate matching without inventing new metric sorting semantics.

Keep logging synchronous and IO-free. Initialize association knowledge from authoritative start/resume state and retain valid locally accepted associations; validate atomically before queue mutation with the existing common contracts. Keep server validation authoritative for direct HTTP/MCP/CLI recording. Preserve omitted-UID support and reject contradictory supplied UIDs at existing resolution/membership owners.

Fix aggregate acknowledgement at the current outbox owner, preserving stable retry identities, all existing fence consumers and nonblocking audit shedding/failure behavior. A terminal partial refusal must reach the recording caller; transient failures must not acknowledge early or discard the operation. No alternate delivery subsystem is needed.

Complete only the approved core Rust access path and metadata/borrowed input contract. Correct factual docs and OpenAPI response declarations without changing canonical runtime rejection semantics. Delete the one new redundant path attribute without reorganizing unrelated tests.

Non-goals: multi-writer admission, leases or ledgers; new SQL analytical history; sampling or Artifact publication; Python/TypeScript ergonomic wrappers; UI; a new guide; changes to product search semantics; new dependencies or unrelated refactors. TDD history stays VIOLATED; do not undo working code or manufacture historical RED. New executable remediation follows the ordinary test-first process.

## Observable closure scenarios

Each scenario references existing obligations. Add assertions at the actual owning seam and retain connected journeys; record the final exact new test selector before RED rather than inventing one here.

1. **Whole-history selection** — FIND-TASK-003-1, REQ-007. Through the public search path with real server/Postgres/Bifrost, record more than 1,000 eligible trials and make an older trial the sole parameter match, a winning best result and a later-finishing result. It remains discoverable/ranked correctly; bounded pages enumerate all eligible results and only report exhaustion after the final result. Pin bounded selection mechanics internally if needed. Tier 1 Rust journey plus the narrow query seam.
2. **Version-stable continuation** — FIND-TASK-003-2, REQ-007. Search by name with multiple V1 results and one-item pages; publish Active V2 between pages. Continuation stays on exact V1, while a fresh search selects V2. Existing changed-query cursor refusal and tenant checks remain valid. Tier 1 Rust journey.
3. **Context-aware predicates** — FIND-TASK-003-3, REQ-007. One Run has multiple latest same-name metric series with different contexts and values. An unqualified predicate matches any qualifying series, qualified predicates honor their context, multiple predicates remain AND, and missing metrics do not match even `ne`. Tier 1 search journey; a small predicate test can support it.
4. **Admission leaves valid work intact** — FIND-TASK-003-4, REQ-003/004/005/007. Queue a valid record, reject an unassociated context and invalid descriptions immediately with the exact catalog code, then deliver/end and read the valid record. Rejected inputs consume no capacity. A context associated earlier on the handle works immediately, after delivery and after sequential resume. Update the existing journey that currently expects local success/late rejection. Tier 2/in-process writer tests plus focused real Rust journey.
5. **Exact identity stays exact** — FIND-TASK-003-5, REQ-003/007. Contradictory supplied UID for a valid tuple cannot record a metric as another Card or match an exact Experiment/Model/Data/source filter. Assert refusal/no retargeting and unchanged recording; matching and omitted UIDs remain supported. Real recording/query negative journey with exact errors and focused resolver tests where appropriate.
6. **Split delivery cannot succeed early** — FIND-TASK-003-6, REQ-002/005/009. Force one multirow FencedRows operation into multiple streams using the existing configurable frame budget. First stream succeeds and later stream has terminal refusal: waiter and final recording completion cannot succeed. With later transient refusal, retain retry and resolve success only after all parts succeed, preserving row identity/counts. Use current outbox fixtures for precise accounting and one real recording seam/journey for the caller-visible failure. The validated supported trigger is a small Scribe request ceiling plus a small and oversized string parameter in one valid batch; no synthetic load or broad fault campaign.
7. **Approved Rust calls compile and work** — FIND-TASK-003-7, REQ-001/003 and public appendix. Existing client exposes experiments; start/resume handle exposes specified metadata; plural logging accepts borrowed typed metric/parameter slices without requiring callers to transfer their batches. Exercise these calls in a focused Rust journey and assert values/metadata after readback. This is core tracking only; hardware remains deferred to TASK-004.
8. **Published recovery contract matches server** — FIND-TASK-003-8, task-owned public contracts. Fetch served OpenAPI and assert tracking operations declare their actual 400 validation response/code alongside existing errors. Submit the corresponding closed-shape request and observe that exact refusal. Verify same-status end success and different-status conflict agree with MCP/client/CLI descriptions; regenerate machine-readable docs. Extend the existing OpenAPI contract suite, with content review for prose and generator checks for generated projections.
9. **Native CLI registration** — FIND-TASK-003-9, TESTING Layout. Remove the redundant new path attribute; the same exact CLI tracking journey remains selected and passes under the existing target. Static diff inspection establishes the structural correction; no new test or target is needed.

## Verification owners and runners

Use existing runners from `mise.toml`: focused Rust SDK journey under the repository Postgres wrapper (the `test:rust-sdk:journey` owner), client writer tests, server projection/outbox tests, HTTP/MCP/CLI tracking journey owners, and `test:principals:integration` for the served OpenAPI boundary. Cargo-backed commands run sequentially. Reuse [verification.md](verification.md) for current exact journey/test selectors and managed migration wrapper; add exact new selectors after implementation.

- Pure/in-process owner test pattern: `mise exec -- cargo nextest run --locked -p <owner> --lib -E 'test(=<confirmed qualified name>)'`.
- Real journey pattern: `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-ai -P journey --run-ignored=all -E 'test(=<confirmed qualified name>)'"`.
- Existing exact CLI regression: `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cargo test --locked -p wyrd-cli --test cli experiment_journey::experiment_commands_record_and_read_a_trial -- --exact --test-threads=1'`.

Run format/lints, dependency and tenant-isolation checks for affected owners, codegen checks for changed projections, and docs checks for corrected references. Run applicable SDK projection checks only when those projections change. Do not substitute builds for behavioral proof or run the whole integrated journey/gate aggregate merely to close these bounded findings. Preserve valid earlier evidence for unchanged paths, and record actual RED/GREEN results and execution limits against these closure scenarios.
