# Independent validation of the mandatory performance-evidence proposal

Conclusion: **CONFIRMED** as an `EVIDENCE_GAP`, not a measured performance regression. Fixed candidate `5f1b600a656332403d2a8639998e25a6105d8c71`, base `12c424aeb439ed209a5df845d7bf772ad8410486`. This focused check independently validates the fresh validator's proposal; it does not validate this reviewer's SYS-01 finding. No builds, tests or benchmarks were executed for this check.

## Authority and applicability

The coordinator supplied the exact maintainer-approved repository preference #24, recorded `2026-11-12T15:24:20.794Z`:

> For a change that touches a hot path, return PASS only when the review does both: it lists every wait on PostgreSQL, Scribe, object storage, or Vault that the change adds or moves, each matched to a sanctioned wait; and it includes a full, clean `mise run bench:l1:<engine>` run with verdict VALID, compared with the newest record for the same experiment and host under `benchmarks/history/`. Smoke, `--steps`, and `--allow-dirty` runs do not count.

This is an explicit review acceptance requirement. The earlier report's conclusion against inventing a full-run gate relied on the scoped spec/task without the complete wording and provenance of that preference. With the explicit instruction now supplied, that conclusion is revised: the full-run requirement already exists and is not an invented performance threshold.

The candidate directly changes existing verification and Agent hot paths, independent of whether an author selects an external MCP source:

- `crates/vala/vala-verify/src/blocks/tools.rs:921`: `Dispatch::call` is the shared admitted tool execution/recording path. The changed result handling at `:968–1004` serializes `ToolOutput.value`, includes media in capped result handling, then returns `Delivery`. Built-ins and external tools use the same path. `RecordedTool::invoke_content` at `:1302–1307` reaches it for provider calls.
- `crates/vala/vala-verify/src/blocks/tools.rs:1023–1033`: provider-linked invocations now call `inner.invoke_content` for every declared tool; existing JSON-only tools reach the default adapter at `crates/skald/skald-tool/src/trait_.rs:73–75`.
- `crates/skald/skald-agent/src/loop_runtime.rs:669–735`: the real tool loop now invokes typed content and carries media through journal/session/conversation delivery. The branch is reached by ordinary existing tool calls.
- `crates/skald/skald-agent/src/request_builder.rs:124–157` and `:401`: every continuation iterates tool results through the changed provider result-message builder, including results with empty media.

These are production paths executed during ordinary hosted Agent verification. Hot-path applicability does not require proving a slowdown. The system review's wait-mapping table addresses added/moved waits; satisfying that half does not waive the separate benchmark-evidence half.

## Evidence checked

TASK-002 scenario 5 (`changes/active/verification-agent-evidence-context/tasks/TASK-002-agent-tool-sources.md:247–271`) supplies only `mise run bench:l2:verification -- --smoke --allow-dirty`, twice at `92e0b1295`, with one internal selection variant per run. The existing official reader was executed during the preceding system review for both named records. Both report VALID but explicitly label themselves smoke, dirty overrides and functional reduced-control evidence, never qualification. Thus they are expressly excluded by preference #24, even though they supply useful scoped REQ-013 measurement.

No full clean `bench:l1:verification` result or newest matching experiment/host history comparison is recorded in the supplied task evidence. `benchmarks/history/` is absent from this checkout, so this check cannot identify or inspect the required newest reference. That absence does not transform the existing smoke runs into qualifying proof.

## Later instructions and supersession

Approved revision 8 REQ-013 requires measuring internal dispatch overhead and states that no fixed latency or external-network performance claim is made. Original TASK-002 scenario 5 calls its scoped measurement a measurement, not a numerical performance gate. Neither text explicitly waives preference #24's required full clean review evidence. The requirements can coexist: perform the scoped product comparison, preserve the absence of a new fixed latency claim, and supply the existing repository-required full-run qualification and reference comparison before PASS. The task's narrower measurement mechanics cannot silently override the maintainer's explicit review acceptance condition.

The current user summary discloses smoke-only evidence and missing full-run coverage. Disclosure is not authorization to waive the missing acceptance evidence. No later explicit waiver was provided to this reviewer. `TESTING.md:86` and `:171–175` describe general benchmark scheduling/opt-in operation, which does not negate the more specific maintainer hot-path review condition.

## Finding boundary and smallest closure

Starting condition/trigger: this candidate changes shared verification dispatch and Agent continuation hot paths and is presented for task acceptance. Expected: before PASS, a full clean `mise run bench:l1:verification` with VALID verdict, plus comparison against the newest history record for the same experiment and host, alongside the sanctioned-wait mapping. Actual: supplied evidence consists of excluded dirty smoke L2 runs, with no required full L1 comparison. Consequence: the mandatory acceptance proof is absent; there is no basis to assert an actual regression.

Smallest correction: supply a full clean run bound to the reviewed implementation and use the existing official readers/comparison workflow against the newest matching history record. Make the history source available when obtaining that reference. No production changes, new benchmark framework, additional performance threshold, external-network benchmark, or allocations instrumentation is justified solely by this finding. If the full run fails, diagnose that actual failure at its owner. Alternatively, only an explicit maintainer waiver can remove the existing acceptance requirement; spec wording about absence of a new fixed latency claim is not such a waiver.
