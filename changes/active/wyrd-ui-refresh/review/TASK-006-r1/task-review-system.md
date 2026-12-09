# TASK-006 system boundary review

Subject: candidate d5bb1b09e8b74f15b00c51a439487c638a3e88ea, cumulative base 6f13dfc33. Original task: changes/active/wyrd-ui-refresh/tasks/TASK-006-platform-performance.md. Approved contract: spec.md revision 4. Source remained unchanged.

Scope: self-collection lifecycle, failure propagation, bounded staging, operator/tenant/external independence, recursion, seven-day visibility and physical expiry, and waits added to customer execution. Privacy, platform authorization and peer trust are separately assigned boundaries; UI and metrics are separately assigned to primary review.

Authority read: the revised task-review skill and TESTING.md, changes/implementation-execution.md and changes/spec-driven-development.md from the maintainer-specified wyrd-ui-refresh worktree; repository AGENTS.md and maintainer style; spec REQ-021–024, REQ-030–031; task S01a/b, S02c, S04a/b; implementation-plan.md maintainer decisions and hard rules; design/platform-performance.md collection decisions; Bifrost platform sentinel and recovery/telemetry authority. No nested AGENTS.md owns these telemetry/server/Bifrost production paths. The revised workflow supersedes historical per-scenario execution-order language.

## Source and proof assessed

- The existing provider builder adds DiagnosticExport behind OperatorExport while retaining TenantExport and the optional external processor. ServerSampler still draws operator sampling independently of a remote sampled flag. DiagnosticExport remembers only sampled catalog spans with the serving request's existing sink, then constructs the closed record on completion. Its on_end staging is synchronous and does not export remotely.
- Boot attaches DiagnosticWriter only after the Bifrost node identity and outbox exist, and only for enabled self-collection: boot/mod.rs:1350. The resource stamps the boot NodeId, role, build version and fixed service identity. No additional queue or publication protocol is introduced. The existing server shutdown drains the same Scribe outbox before shutting down Bifrost; journeys finish through that shutdown.
- DiagnosticWriter::stage, writer.rs:82, checks the 4 KiB ceiling and independently try-acquires one of 2,048 permits before staging ScribeWrite::ServerSpans on the process outbox. Its held bytes still use existing encoded_len weight accounting in scribe_outbox.rs:2239. The producer does not wait for a permit or acknowledgment.
- The outbox's unchanged delivery machinery continues to batch by destination, split frames, execute blocking encoding off the request thread, retry with stable frame identities, and use the existing Scribe batch-id fence. Newly admitted system-owned spans reuse this machinery and the canonical span binding. No demand for guarantees beyond its existing idempotency window is justified.
- Task C3 covers the in-process cap/oversize test at scribe_outbox.rs:4068. Its assertions show 2,048 pending diagnostics, 17 overflow/oversize drops, a tenant copy still accepted, and subsequent system-owner delivery. The test also explicitly exercises an unattached sink; see SYS-02.
- Task C4/C9 cover real single-server and role-separated multi-replica journeys. The cluster has two Oracle-only emitting replicas and a separate Scribe pod; each reader loads each emitted trace, verifies replica identity and duplicate-free span IDs, and counts each trace once. The ordinary tenant journey confirms native collection with no external collector. The disabled-collection journey verifies no system-owner span rows, zero local collection health and successful tenant work. The diagnostics unit seam at diagnostics.rs:387 exercises ratio zero despite sampled remote context. Existing tenant-copy/provider tests remain in place.
- TraceReads search clamps to seven-day visibility, bounds the requested window/page, uses a stable start-time/trace-ID cursor, and fixes the system span binding through SystemReadAuthority. Detail uses start-time/span-ID paging, a seven-day lower bound, honest missing-parent coverage, and same not-found for unknown or expired first-page IDs. Both enter the two-read try-acquire pool and five-second deadline. Duplicate IDs are suppressed within returned pages; durable replay protection remains the existing Scribe identity mechanism.
- Forge discovery includes the private spans name; binding_expiration in tables/mod.rs:1363 returns the seven-day deployment horizon only for SYSTEM_OWNER's spans. Planning and claimed-commit revalidation both resolve through it. Tenant spans resolve Retained and stop before table reads. This is a small extension of TASK-009, with no new durable policy state or retention workflow. Listing tenant spans alongside the private binding is acknowledged, but each is skipped immediately; no speculative scalability finding is raised.
- The real Forge journey at partition_expiry.rs:488 stores old and recent diagnostics plus old tenant spans through the same process outbox, proves the old diagnostic is already unreadable before cleanup, runs production maintenance, proves only the old system partition leaves the live snapshot, confirms recent trace readability, and confirms tenant spans neither expire nor accept a policy. C9 also reruns the inherited expiration journeys and focused Redux expiry suite.

## Added or moved waits

| Path | PostgreSQL / Scribe / object storage / Vault wait added or moved | Existing sanctioned owner |
|---|---|---|
| Sampled customer span start/end → DiagnosticExport → DiagnosticWriter::stage | None. A short process mutex insert/remove, closed record allocation, encoded-size check and semaphore try-acquire occur inline; no await or capacity wait. | Existing sampled span completion and nonblocking process outbox staging; REQ-024 explicitly allows bounded projection work. |
| Process outbox delivers new diagnostic payloads | Existing Scribe ACK/local-or-private-peer delivery runs in the outbox worker, with existing frame concurrency and retry behavior; no wait moves onto the producer. | ScribeOutbox/ScribeSink and Bifrost ingest acknowledgment contract. |
| Private platform trace read | SystemReadAuthority catalog/authorization reads and Oracle admission/execution may wait on PostgreSQL, Scribe live tail or object storage as normal Oracle work. These are caller-requested diagnostic reads under the five-second deadline and two-read pool. | Existing SystemReadAuthority, ScheduledQueryCaller and Oracle read admission. This is not additional work on a customer operation. |
| Forge diagnostic partition expiry | Existing discovery/cutoff/policy, catalog/manifest and fenced commit IO runs on the background maintenance path. No ingest/query wait added. | TASK-009 Forge expiration and existing lease/fence/recovery/cleanup. |
| Vault | None added or moved in this boundary. | Existing boot/configuration owners. |

The source does not justify a benchmark gate; the current maintainer instruction excludes one. The bounded staging design is proportionate to this UI capability.

## Proposed findings

### SYS-01 — Private diagnostic reads still record their own HTTP origin

Classification: INCORRECT. Authority: REQ-022 requires trusted private diagnostic read/write origin and descendants to be excluded from platform projection; task S02c promises no recursive platform projection.

Location: crates/wyrd/wyrd-server/src/components/platform/telemetry/traces.rs:394 only instruments the internal read future with diagnostic_work. The outer platform handler/request remains outside that marker. DiagnosticExport records a sampled catalog `request` span without this origin marker. The real journey at crates/wyrd/wyrd-testing/tests/bifrost/server/platform_telemetry.rs:338 explicitly permits the reads' request edges and checks only that `bifrost.*` row count does not increase.

Starting conditions and trigger: native self-collection enabled with operator sampling admitting the request; an authorized administrator calls trace search or trace detail, including ordinary Performance usage. Expected: that diagnostic-read origin and its descendants do not enter the private diagnostic stream; permission audit and normal metrics remain active. Actual: internal Oracle/Scribe descendants are excluded, but the enclosing HTTP `request` edge is persisted as another server diagnostic. The test's own fixed-end pagination comment and recursion comment acknowledge those new read-origin records.

Consequence: inspecting diagnostics adds diagnostics of the inspection itself, polluting the stream and violating the explicit feedback boundary. This is a normal authorized use, not an exceptional or malicious input.

Smallest correction: carry trusted diagnostic origin across the entire platform diagnostic read at the existing request/projection owner, including exclusion of its root edge. Do not use a caller-controlled header and do not disable permission audit or regular metrics. Strengthen the existing real journey to compare diagnostic trace/span identities produced by repeated reads, rather than permitting HTTP roots and counting only Bifrost operation names. Preserve independently traced customer operations. No extra queue, persisted state or generic recursion framework is needed.

### SYS-02 — Unattached diagnostic sink drops without the required count

Classification: INCORRECT. Authority: REQ-021 explicitly says boot before sink attachment skips/counts; design/platform-performance.md collection decisions repeat skip/count rather than startup buffering.

Location: crates/wyrd/wyrd-server/src/scribe_outbox.rs:1211, ServerSpanSink::stage_diagnostic. When diagnostics.get() is None, the function silently returns. DiagnosticWriter's dropped counter and dropped-total metric exist only after attachment and are not updated by that branch. The seam test at scribe_outbox.rs:4104 deliberately stages before attachment and asserts only that no write occurred.

Starting conditions and trigger: a diagnostic is offered to the existing server sink before DiagnosticWriter attachment. Expected: immediately skip and count the dropped record without a wait or startup queue. Actual: skip succeeds but no counter records that known loss. This is an explicit mandatory lifecycle branch, already exercised by the candidate's own owner test.

Consequence: startup/unattached loss is invisible even though the approved collection contract requires counting it. Status may later report zero dropped records after the writer is attached.

Smallest correction: count this branch at the existing sink/telemetry counter owner using bounded process-local state; preserve the disabled-collection semantics and avoid a startup buffer. Extend the existing unattached-sink assertion to verify the required count and no staged write; keep full/oversize and tenant independence assertions. No production redesign is justified.

## Verification limits

This review inspected the actual cumulative diff and actual assertions, rather than taking scenario PASS labels as proof. Supplied C3/C4/C9 execution records are accepted where their assertions prove the claim; they do not prove SYS-01 or SYS-02. The root review established no production/test changes between the evidence commit 6194e9d8b and the candidate. The candidate-specific external lints log ends exit 0. No additional Cargo process was launched against the shared warm target. The root's mise trust probe failed because it tries to create a symlink outside the writable sandbox; this is a setup limitation, not a product defect. git diff --check for the cumulative subject is clean and HEAD remains the stated candidate.

No broader lifecycle, retention, failure-isolation or added-wait defect was established. The two proposals above require independent validation before retention.
