# TASK-009 lifecycle and invariant review

Base: `e4267375016073e74462c74babf1c6be0b6b669a`.
Candidate: `c5f915fbcdbda461e997e9751a9779fdcdb12e3e`.
Authority: approved SPEC-tool-discovery revision 2, REQ-033–035; root AGENTS; architecture/wyrd-design.md Agent tool execution/concurrency contract (around 2702–2740); architecture/wyrd-security-posture.md accepted-run and ToolBridge boundaries (163–185, 941–959). Subject and local packet hashes: subject.md.

## Boundary and evidence inspected

This review owns hosted request allowances, concurrency/settlement, cancellation and tracked tasks, recording/delivery, provider adaptation and continuation. Security selection is separately reviewed. I inspected the cumulative diff, ToolSession::resolve, ControlTool::answer and AgentTool implementation, Dispatch::spend/call/invoke/permit, ToolBridge, Delivery, Invocation::spawn/blocking/code and HostedTools settlement, Sandbox nested-call ownership, and the actual assertions in controls units, blocks_agent adapter/growth/bridge/cancellation/publication/settlement tests, server extraction settlement test, and the added session_journal continuation test. CodeGraph was used before source tracing.

No test execution was performed by this specialist; C1–C3 and C8 are implementation-recorded execution evidence, not independently rerun results. The findings below distinguish the source-proven defect from an absent regression test.

- REQ-033 fixed exposure/selection: fixed three Control variants and fixed descriptor constructors, empty selection returns none; growth checks inspect actual prepared tools/messages. No additional lifecycle defect found.
- REQ-034 underlying records/media/call IDs: ControlTool invokes Dispatch::call with original provider call ID and Model recipient; Dispatch retains exact typed identity, original nested arguments, existing byte/digest/media delivery and one record. ToolBridge still resolves only allowed builtins and cannot resolve controls. Existing publication test exercises the routed call and original call-ID anchor. No additional defect found.
- REQ-035 request count/input bounds: spend occurs before parsing/lookup, outer envelope checked before nested validation, invocation avoids double spend. Actual unit assertions cover each refusal and spent count. No defect found in these paths.
- REQ-035 schema preparation: Catalog retains OnceLock validators per selected binding/catalog lifetime. Compilation is lazy once per entry, rather than repeated on invocation; source inspection establishes caching. No separately material violation retained for that private scheduling choice.
- REQ-035 continuation/adapters: three tool-capable adapters assert fixed exposed controls, delivered describe and invocation outputs, underlying record and recipient. Added session test reconstructs real session turns with a removed describe exchange, preserves invocation call/result/media, rediscovery returns identical schema, invocation counter remains one. This is the approved existing continuation seam, not full TASK-007 compaction. No additional defect found.
- REQ-035 discovery result-byte enforcement is being independently inspected by the primary reviewer and is not duplicated here.

## Proposed finding INV-1 — preserve the concurrency permit across the spawned hosted call

Classification: **INCORRECT** (regression).

Requirement: REQ-035 requires reuse of existing concurrency/cancellation behavior; architecture/wyrd-design.md:2726–2728 bounds active non-code calls of both origins together. The existing owner explicitly keeps a blocking operation admitted until its actual work settles, even if its async call is dropped.

Location: crates/wyrd/wyrd-server/src/verification/hosted/tools.rs:433–437 (`Invocation::spawn`); affected consumer `Invocation::blocking` at 1061–1066. Vala producer: crates/vala/vala-verify/src/blocks/tools.rs:1013–1016, 1097–1113.

Starting state and trigger: an ordinary hosted Agent selects `code.run`, `fs.extract`, and a read/list tool, with concurrency cap 2. A program starts an unawaited nested extraction, awaits another short nested read/list, then completes normally while the extraction is still executing on the blocking pool. The model continues and invokes two non-code tools. An equivalent caller drop of an admitted blocking call has the same failure mechanism.

Expected: the unfinished extraction retains one concurrency permit until its real blocking work ends; at most one following non-code call can begin while it remains active.

Actual: Dispatch installs the permit in Tokio task-local `ACTIVE` while polling the builtin tool. The newly added Invocation::spawn creates a separate tracked Tokio task and transfers only Invocation, tool, arguments and call ID, plus tracing span. Tokio task-local scope does not propagate to that task. Consequently `Invocation::blocking` calls `hold_permit()` outside ACTIVE and gets None. The permit remains in the caller task-local slot. When the nested async call is dropped, that slot drops the permit immediately; AbortOnDrop aborts the spawned async waiter, but already-started spawn_blocking work continues. Following calls can now acquire all permits while the old extraction is still running. The tracker preserves workspace lifetime and final settlement, but it does not enforce the shared concurrency cap during the continuing attempt.

Supported path evidence:

- Hosted builtin adapters all route through Invocation::spawn; fs.read/fs.list/fs.extract actually use Invocation::blocking (tools.rs:538–555).
- Sandbox owns pending calls in program-local FuturesUnordered (sandbox.rs:549, 1124–1125), polls them alongside interpreter turns (1132–1143), and returns immediately on normal Complete (562), dropping pending futures. Its FunctionCall handler pushes nested calls before resuming interpreter with a future (around 690–705). This permits pending work to outlive a completed program; normal completion does not raise Halt.
- Existing server `code_bridge_preserves_declared_tool_boundaries` contains an unawaited `pending = call_tool(...)` program (pg_hosted_artifacts.rs:2612), demonstrating this is the supported interpreter bridge rather than arbitrary direct use of private Rust types. That fixture ends in a Python error and does not itself prove the normal-completion race.
- The next model turn is allowed after successful code.run; ControlTool returns the successful Delivery through the ordinary Skald tool result/conversation path. Host-work settlement is registered once and awaited at attempt end (HostedTools::open tools.rs:321–338); it does not block each next model request.
- Existing `interrupted_blocking_work_keeps_its_permit` (blocks_agent.rs:3531) asserts precisely the required retained-permit invariant, but its HeldWork double calls hold_permit directly (3395), bypassing the production Invocation::spawn boundary. The server `extraction_settles_before_workspace_release` similarly calls Invocation::blocking directly (pg_tests.rs:595). Both can pass despite this regression.

Consequence: active blocking work can exceed the authored shared cap after an abandoned nested call, defeating the required bounded concurrency invariant. This is not a workspace lifetime or eventual-settlement failure.

Smallest correction boundary: preserve the existing admitted permit context through the fresh-task boundary so Invocation::blocking can transfer ownership into blocking work. Keep the fresh stack, existing TaskTracker/AbortOnDrop lifecycle, one allowance charge, original record/media/call ID, and current workspace settlement. Do not introduce a second semaphore or execution registry.

Closure: a focused test must cross the actual hosted BuiltinTool → Invocation::spawn → Invocation::blocking boundary with held noncancellable work. Drop its async call after work starts, keep the session alive, and assert a following non-code call remains gated until the work is released; then assert completion and ordinary settlement/recording. Retain the existing Vala invariant test and server workspace-settlement proof. The narrowest credible tier is server owner-local integration using the existing hosted test setup; run the exact new selector plus existing affected cancellation/settlement selectors through mise/repository Postgres lifecycle where required. No benchmark or broad journey rerun is implied.
