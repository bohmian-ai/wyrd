# Verification reconstruction inventory

[Engine recovery](notes.md#7-reconstruction) uses these facts for queued replay and authorized
inspection. Direct runs retain the submitted inputs and completed outcome
only. The four-core-table layout and persistent per-revision directories were rejected.

## What must survive

A fact belongs in recovery when losing it could change the next action,
repeat accepted work, alter a budget, change a published result or break
later inspection. The [current state](../../../../crates/wyrd-spec/src/verification/state.rs#L50-L102)
serves all of these. The [engine restore loop](../../../../crates/vala/vala-verify/src/blocks/engine.rs#L413-L449)
consumes only a subset.

| Fact | Minimum retained information | What can be rebuilt or omitted |
|---|---|---|
| Admission and authority | Tenant, execution, exact Verifier, subject and parent identity, origin, accepted scope/key/digest, routes, source/policy pins and original input or selector. Preserve existing group, schedule and PR activation rules. | Resolve versioned plans and selectors through their current owners. No copy of selected observations, input values or compiled clients per revision. Keep historical identity after Card removal. |
| Scheduling | PostgreSQL owns the live claim token, attempt, original admission time, deadline basis, retry, cancellation and waits it coordinates. | Recalculate remaining time from the original deadline. Never extend it on reclaim or persist process clocks, futures, permits or ready queues. |
| Attempts | Logical producer (step, item, iteration, attempt), occurrence sequence, released flag, tool spend and settlement if any. Sequence distinguishes a released attempt reused under the same producer. | Derive highest spent attempt and tool count by instance. A released attempt need not consume a retry. A retained publication can make the attempt spent. [Mutation rules](../../../../crates/wyrd/wyrd-server-verification/src/state.rs#L1090-L1169). |
| Outcomes and routing | Save each [action settlement and sources or executed requirement](../../../../crates/wyrd-spec/src/verification/execution.rs#L896-L919) once, frozen fanout items and speculative disposition with reason. | Restore settled nodes and derive readiness. Never call a provider again to rediscover a recorded value or re-decide an accepted branch. |
| Publications | Sequence, producer, public value or manifest, exact private File references, stable call ID, argument digest, lineage and retained byte charge. | Rebuild budget totals and receipt lookup. Never rediscover a File by digest. A call ID reused with changed arguments conflicts. [Publication owner](../../../../crates/wyrd/wyrd-server-verification/src/state.rs#L923-L960). |
| Suspension | Waiting slots and task associations, approval occurrence and issued ID, accepted slot to evidence ID, ordered Agent continuation since its last compaction. | Resolve approval decisions and deferred values at existing owners. Explicitly clear satisfied waits and replace superseded session turns. [Continuation rules](../../../../crates/wyrd-spec/src/verification/state.rs#L320-L341). |
| Terminal success | Chosen result ID, exact start/end, verdict, ordered detail recipe and any final-only values. Bind delivery to the selected revision and existing immutable context. | Rebuild identical output and summary without graph evaluation. Never infer the selected result from the newest delivery. |
| No result | Terminal kind, time and sanitized error with retained identity. Cancellation before the first checkpoint needs the post-commit status record. | No synthetic judgment, empty output or compulsory checkpoint for a queue-only cancellation. |

### Why a terminal result ID alone loses data

An action [settlement](../../../../crates/wyrd-spec/src/verification/execution.rs#L896-L919)
does not capture its output. The [engine](../../../../crates/vala/vala-verify/src/blocks/engine.rs#L918-L966)
adds captured output and orders the final steps and requirements. Some
skipped or missing-value decisions have no invocation settlement. The
[runner](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L568-L578)
removes declared evidence, leaving engine-added evidence. The [writer](../../../../crates/wyrd/wyrd-server-verification/src/results.rs#L182-L201)
and reader preserve those additional originals for citations. The
[history contract](../../../../architecture/bifrost-design.md#L507-L515)
preserves engine-added citation evidence alongside the selected outcome.

For each final item retain a reference to an exact immutable settlement
plus any final-only fields, or the final item inline if it has no settlement.
Preserve original plan order, captured outputs, checks, provenance, tool
records and added evidence. Reuse exact accepted publication references
where they already identify the value. Do not run today's verdict rules or
read a mutable plan to reconstruct yesterday's answer. Validate against
the original encoded public outcome, including null versus absent values.
A crash before output delivery must leave this entire recipe recoverable.
