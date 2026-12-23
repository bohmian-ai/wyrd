# TASK-002 system boundary review

Status: **FIX_REQUIRED proposal, pending independent validation of SYS-01**. Fixed candidate: `5f1b600a656332403d2a8639998e25a6105d8c71`; base: `12c424aeb439ed209a5df845d7bf772ad8410486`. The initial guard interruption was withdrawn by the coordinator: `97925bd368ed87445c2427f4a61b1f873b736033` only commits the already supplied spec/task files with matching initial fingerprints, and its diff against the fixed candidate is empty for crates, SDKs, fixtures and docs. Reviewed source and supplied authority are unchanged. No Cargo commands or runtime tests were run by this reviewer. The existing official benchmark reader was executed for both recorded smoke runs.

## Scope and source coverage

Attempt/retry/recovered execution source lifetime, connection reuse, cancellation/error propagation, and the scoped REQ-013 performance evidence. Read the task-review skill, review subject, supplied approved revision 8 spec, TASK-002 scenarios/evidence, relevant architecture passages, agent docs, testing rules and benchmark rules. Used CodeGraph before source searches/tracing.

- `HostedTools::open` (`crates/wyrd/wyrd-server/src/verification/hosted/tools.rs:208`) invokes `pinned` before creating one attempt's tool session. `pinned` resolves an exact Card and discovers definitions (`:156–185`); each `Remote` holds the Card and its selected schema through the session (`:276–298`, `:828–883`). The candidate's latest commit removes the task-keyed source cache. This structurally matches approved rev8: hold within an attempt, resolve again on later attempts/recovery.
- `AgentExecutor::invoke` (`crates/vala/vala-verify/src/blocks/agent.rs:447–583`) opens a session on each execution and drops it after the run. Engine `attempt` (`crates/vala/vala-verify/src/blocks/engine.rs:1896`) constructs and executes another BlockCall on retry; execution-wide and per-step timeout wrappers cover source binding as well as the model loop (`:868`, `:1951`). These are structural observations, not executed recovery proof.
- `ExternalMcp::connection` (`crates/wyrd/wyrd-server/src/mcp/external.rs:352–372`) rereads registration and reuses a live connection keyed by tenant/Card UID. It releases the cache lock before connecting. `call` uses existing cancellable requests (`:291–325`), failed exchanges remove only the matching cached connection (`:332–340`), and the existing Abandoned drop sends cancellation (`:579–609`). The existing `registrations_stay_inside_their_tenant_and_destination` test (`crates/wyrd/wyrd-mcp/tests/bifrost/mcp/external.rs:698`) asserts remote cancellation and subsequent connection usability; this reviewer did not execute it.
- Newly introduced external awaits comprise source resolution, upstream discovery and remote calls through the existing owner. REQ-010/013 expressly require these operations. Built-in dispatch does not gain those waits when sources are empty. No new pool/runtime/client construction on the healthy per-call path was identified. Per-call registration reload preserves the expressly required independent revocation check. The wait mapping below completes the bounded changed-path audit.

## Proposed finding — requires independent validation

### SYS-01 — EVIDENCE_GAP: retry/recovered-run rebinding lacks executable proof

Authority: approved revision 8 REQ-010 explicitly requires a later attempt or recovered run to resolve again; root AGENTS testing rules and TESTING.md require observable journey proof for user-facing behavior. Locations: TASK-002 evidence lines 151–155; source journeys `crates/wyrd/wyrd-mcp/tests/bifrost/mcp/verification.rs:3022` and `:3200`; implementation binding at `hosted/tools.rs:217`.

Supported trigger: an unversioned source binds v1, that attempt ends/interruption occurs, registry/catalog changes to v2, and the same execution retries or recovers. Expected: subsequent attempt binds the then-current version and definitions. Available assertions cover version/catalog changes between calls of one attempt and separate new judge invocations. They do not drive a retry or recovered execution. The task's claim that no recovery state means nothing needs testing does not establish the promised transition. Code appears structurally consistent; no incorrect implementation is alleged.

Smallest potential correction, subject to independent validation: add focused existing-owner journey coverage for retry/recovery with real registered discovery, checking offered definitions and retained exact Card provenance. Production changes are unnecessary unless the test exposes a defect. Do not infer new checkpoint persistence requirements.

### Task wording alignment, not a new product decision

TASK-002 metadata still says revision 6 and scenario 2 lines 109–110 says recovery retains the first identity. Approved revision 8 and current user steering settle the opposite behavior. The later evidence note acknowledges rev8. Align the original task mechanics and any contradictory owning wording with the already approved per-attempt behavior through the existing planning owner. This is bounded documentation alignment, not evidence that the source must retain v1 across recovery and not a request for another material design decision.

## Performance evidence limits

REQ-013 requires measurement of internal dispatch overhead against the existing local path and makes no fixed latency/external-network claim. TASK-002 records matched smoke runs at `92e0b1295` using tool_names versus tool_sources through the same internal code.run path, with CPU/latency/memory and no errors. The candidate's subsequent change is the external-source binding lifetime; the built-in source-empty path is structurally unaffected. The report discloses no allocations/backend-wait diagnostics and one repetition per variant. Smoke results are diagnostic under benchmarks/AGENTS.md, never performance qualification. The reviewer executed the official reader for both existing records; both report VALID, explicitly flag smoke as functional reduced-control evidence, and match the task’s quoted summary. No new benchmark was run.

The supplied narrower spec does not itself demand a clean full L1 qualification; TESTING.md describes benchmark experiments as opt-in and qualification separately scheduled. Do not turn the scoped measurement into a numerical performance gate. The coordinator must reconcile any applicable explicit maintainer hot-path qualification instruction with this narrower approval; this scoped review does not certify performance qualification. The current approved change asks for the scoped measurement, not a numerical acceptance threshold or new external-network claim. No new full-benchmark blocker is proposed.

## Added/moved wait mapping and failure scope

| Changed path | Wait and owning approval | Preservation |
|---|---|---|
| `HostedTools::open → pinned` | Resolve exact Mcp Card via existing registry, then official discovery; REQ-010 explicitly requires per-attempt resolution and definitions, REQ-013 reuses the existing remote owner | Once per selected source per attempt; an empty source list adds no I/O; no per-call discovery |
| `Remote → Invocation::remote` | Existing permission/audit owner then existing external MCP call; REQ-010 requires independent source availability/revocation enforcement before arguments leave, REQ-013 requires shared remote resources | Existing tenant/UID connection cache and screened destination owner; no new per-call client/pool/runtime or lock held across network I/O |
| `RecordedTool → Dispatch → invoke_content` | Replaces the existing invocation await with the typed-content equivalent | Existing semaphore concurrency, argument/result byte limits, tool spend and halt/error recording remain shared; new media bytes count in the capped output digest/size path |
| Latest candidate source-cache removal | Moves external resolution/discovery from first action attempt to each attempt | This extra inter-attempt work is expressly required by approved rev8; intra-attempt calls retain their bound definitions |

Binding failure becomes `BlockError::Terminal` for that invocation; remote call failure is delivered through the existing structured/plain tool error path and call record, not a process-wide shutdown. Existing execution/step timeout wrappers include binding. The shared owner handles cancellation and reconnect-after-failure; no new recovery store or persistence protocol was introduced. These are source conclusions; no source defect in these paths was identified.

## Boundary outcome and verification limits

REQ-010 within-attempt hold and new-invocation rebinding have real registered-discovery journey assertions. The explicit retry/recovered-execution transition remains the SYS-01 evidence gap; no implementation bug is alleged. Connection ownership/reuse, bounded dispatch and cancellation reuse existing owners. The existing smoke A/B supplies scoped internal selection measurement only, and does not prove allocations, isolated per-dispatch waits, production capacity, or external-network performance. Broad qualification is outside this bounded claim.

The only proposed blocking finding is SYS-01, pending the fresh validator. Bounded task wording alignment is settled by the already approved revision 8; it does not require another material product decision. Historical TDD violations disclosed in TASK-002 remain separate from these behavioral observations. All runtime execution results cited are implementation evidence inspected by source, not tests rerun by this reviewer.

## Focused validation addendum

The fresh validator proposed a separate mandatory performance-evidence gap using the complete maintainer preference #24 (recorded 2026-11-12T15:24:20.794Z), supplied after this report. Independent focused validation **CONFIRMED** it in [performance-validation.md](performance-validation.md). That addendum supersedes this report's earlier decision not to propose a full-run blocker: the requirement is an existing explicit review acceptance condition, and REQ-013's absence of a new fixed latency claim does not waive it. Shared Dispatch and provider continuation changes directly touch existing hot paths; excluded dirty smoke L2 runs cannot supply the required full clean L1 VALID run and newest matching history comparison. No performance regression is alleged and no production correction is prescribed without an observed failure. SYS-01 still requires independent validation by the fresh validator.
