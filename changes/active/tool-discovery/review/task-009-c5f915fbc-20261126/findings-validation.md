# TASK-009 independent validation

Recommended verdict: **FIX_REQUIRED**.

Base: `e4267375016073e74462c74babf1c6be0b6b669a`. Candidate:
`c5f915fbcdbda461e997e9751a9779fdcdb12e3e`. Approved contract:
SPEC-tool-discovery revision 2, REQ-030–035. Original task and local authority
documents are identified by the SHA-256 values in `subject.md`; all six hashes
still matched during validation. HEAD still matched the candidate, and no
implementation working-tree modifications were present in the reviewed owners.

This fresh validator read the skill, approved requirements, original task,
four discovery reports, cumulative diff and relevant root/nested rules. CodeGraph
preceded source tracing. Findings were checked against their actual producers,
consumers and authority rather than accepted from reviewer agreement. No source,
test, task evidence or approved specification was changed. No new finding arose.

## Reconciliation

| Proposal | Disposition | Retained ID | Reason |
| --- | --- | --- | --- |
| BEHAVIOR-1 | CONFIRMED | FIND-TASK-009-1 | Hosted discovery returns `Answer::Found` directly, bypassing the session result-byte ceiling required by REQ-035. |
| DOMAIN-1 | CONFIRMED | FIND-TASK-009-2 | Existing upstream output schema is discarded before the new describe projection required by REQ-033. |
| INV-1 | CONFIRMED | FIND-TASK-009-3 | The new tracked task does not carry the task-local admitted permit; noncancellable work can lose its concurrency admission before finishing. |
| REPO-1 | CONFIRMED | FIND-TASK-009-4 | Three new test helpers lack rustdoc despite the explicit mandatory repository rule, which includes test helpers. |

No rejected proposal is retained as optional remediation. The four causes are
distinct. None requires a spec revision, source-worktree integration, additional
SDK conveniences, a benchmark, a provider-native deferred-loading mechanism,
or a new execution registry.

## Validated findings

### FIND-TASK-009-1 — discovery responses bypass the result-byte ceiling

Classification: **INCORRECT**. Authority: REQ-035, reuse existing result limits;
original scenario 6, oversized results.

Locations: `crates/vala/vala-verify/src/blocks/tools.rs:1399–1461`
(`ControlTool::answer` search/describe), `:1490–1494` (`found`), and
`:1535–1563` (result exits). The invocation contrast is `Dispatch::call`
at `:1019–1045`.

Starting state and trigger: a selected catalog with 200 sentinel tools and the
existing 1024-byte session result limit; request `wyrd_search_tools` with query
`sentinel` and limit 20. This is the actual prepared-provider growth test,
`blocks_agent.rs:164` and `:789–878`, rather than a fabricated unsupported input.
A selected external tool with a sufficiently large description or schema also
reaches the describe branch.

Expected: every returned discovery value respects the existing session result
limit, with clear refusal for overflow, one request charge and no target effect.
An inspected schema must remain exact; silently truncating it is not a fix.
Actual: `found` constructs an unrestricted JSON value and the `Found` exits send
it directly into the provider result/history. Only underlying invocations pass
through `Capped(max_result_bytes)`. Count-bounded pages do not bound serialized
description/schema bytes. There is no later session-byte check in this path.

Evidence: source tracing independently confirms the bypass. The primary reviewer
independently reran the exact growth test at this candidate: one passed, nextest
run `18bbf8e7-9f6f-4428-82b0-5d229169ea26`. It asserts 20 complete entries
reach the actual follow-up provider request while its toolset uses a 1024-byte
ceiling. Its exact fixture fields imply a compact JSON size above 2 KiB, even
without the cursor. This size is source-derived, not an instrumented measurement.

Consequence: discovery can exceed an explicit resource boundary and put excessive
metadata into model history, undermining the bounded catalog-growth behavior.

Smallest correction: apply existing capped result serialization/refusal behavior
to the hosted controls' locally answered results at their shared owner. Preserve
one charge, no discovery tool-call record, and exact in-bound schemas. Add focused
oversized search and describe assertions and an in-bound case. Keep the growth
test, adjusting its page size or configured result budget to satisfy the real
boundary. Do not create another accounting system or truncate schemas.

### FIND-TASK-009-2 — external description loses the available output schema

Classification: **MISSING**. Authority: REQ-033, describe must return the available
output schema; Agent discovery projection in `architecture/wyrd-design.md`.

Locations: `crates/wyrd/wyrd-server/src/verification/hosted/tools.rs:307–315`
constructs `Remote` without the discovered `Tool.output_schema`; `Remote` at
`:1313–1325` has no field retaining it, and `:1346–1347` returns `{}`. Consumer:
Vala `ControlTool::answer` at `blocks/tools.rs:1450–1457`.

Starting state and trigger: a selected, registered MCP server advertises a tool
with a nontrivial `outputSchema`; the hosted Agent describes that selected tool.
Expected: the available exact attempt-pinned schema is returned. Actual: the
binding discards it and describe returns `{}`, a universal schema, instead.
The existing remote invocation adapter's broad schema predates this task, but
the newly approved describe requirement expressly requires preserving available
metadata. This is an omission of assigned behavior, not a demand to invent new
output contracts.

Evidence: the binding constructor, `Remote::output_schema` and new describe
consumer establish the loss directly. Public operation describe already projects
the descriptor's optional output schema, so this is specific to hosted binding.
Current external invocation journeys prove execution, identity and permissions
but do not assert a declared external output schema survives description.

Consequence: an Agent cannot inspect the declared result contract promised by
the shared discovery path.

Smallest correction: retain the optional upstream schema in the existing pinned
remote binding and project it through the existing describe path; represent
absence consistently without inventing a contract. Add a controlled external-MCP
hosted journey asserting the available schema is exact and pinned and describe
does not execute the upstream tool. Do not add result validation or a registry.

### FIND-TASK-009-3 — spawned hosted calls lose blocking-work permit retention

Classification: **INCORRECT** / supported concurrency regression. Authority:
REQ-035, preserve concurrency and cancellation; `architecture/wyrd-design.md:2726`
bounds active non-code calls from both origins together.

Locations: `crates/wyrd/wyrd-server/src/verification/hosted/tools.rs:433–437`
(`Invocation::spawn`) and `:1061–1066` (`Invocation::blocking`); producer and
transfer owner `crates/vala/vala-verify/src/blocks/tools.rs:1013–1016` and
`:1097–1113` (`ACTIVE`, `hold_permit`).

Starting state and trigger: a continuing hosted Agent selects `code.run`,
`fs.extract` and a read/list tool, with shared concurrency cap 2. Its program
starts an extraction future, awaits a short sibling call, then completes normally
while extraction remains in the blocking pool. Normal program completion drops
pending bridge futures. Later model calls can then consume the full cap.

Expected: unfinished noncancellable extraction retains its admission until its
actual work ends, leaving at most one additional non-code operation active.
Actual: Dispatch scopes its permit in Tokio task-local `ACTIVE`. The newly
spawned task receives the invocation, arguments, call ID and tracing span but
not this task-local value. `Invocation::blocking` therefore gets no permit from
`hold_permit`. Dropping the caller releases the original permit and aborts the
spawned async waiter, while an already-started blocking closure continues.
Subsequent calls may acquire all permits alongside that continuing work.

Evidence: independently traced the producer, fresh-task boundary and blocking
closure. `sandbox.rs:549` owns program-local pending calls, `:562` returns on
normal `Complete`, `:690–705` creates/resumes bridge futures, and `:1124–1143`
polls outstanding calls while interpreting. This supports the normal completion
trigger without the Python-error path that halts the invocation. The session's
work tracker at `HostedTools::open:321–338` waits at attempt settlement; it
preserves workspace lifetime, not per-call admission during continued execution.
The existing Vala retained-permit test calls `hold_permit` in its double, and the
server extraction settlement test calls `blocking` directly; neither traverses
the production `Invocation::spawn` boundary. The defect is source-proven;
this review did not run a deterministic runtime reproduction of the race.

Consequence: configured active-work concurrency can be exceeded even though
eventual workspace settlement still succeeds. The finding does not claim a
workspace leak, permission bypass or shared-service outage.

Smallest correction: carry the existing admitted permit context through the
fresh-task boundary so blocking work can retain ownership until settlement.
Preserve the fresh stack, tracker, abort behavior, single charge, original
records and workspace settlement; do not add a second semaphore. Add a focused
test crossing the real hosted builtin/spawn/blocking boundary: hold blocking
work, drop its async caller with the session still alive, verify subsequent
admission remains gated until release, then verify normal settlement. Retain
existing cancellation and workspace-settlement evidence.

### FIND-TASK-009-4 — three new test helpers omit mandatory rustdoc

Classification: **VIOLATION** of an explicit documentation gate; no runtime defect
claimed. Authority: root `AGENTS.md:158–160` says every new/changed Rust item has
rustdoc and missing rustdoc blocks merge; `agent_docs/rust.md:233–241` explicitly
includes private and test helpers.

Locations: new `crates/skald/skald-tool/src/discovery.rs:329` (`entry`), `:348`
(`catalog`) and `:371` (`ids`). None has rustdoc. The fixed catalog constructor's
`expect("unique IDs")` also lacks its required `# Panics` invariant.

Starting condition and trigger: review/maintenance of the new shared-catalog
test fixture. Expected: documented fixture roles and relevant invariants.
Actual: these three new helpers lack the explicitly required documentation.
Source and new-file diff independently confirm the omission; compiler/clippy
success does not prove this content rule. This gate is retained because authority
makes it mandatory, not because documentation style affects runtime behavior.

Smallest correction: document these helpers beside their definitions and state
the fixed unique-ID panic invariant. No logic change, new runtime test or
unrelated documentation cleanup is required. Focused content review suffices.

## Reconciled acceptance coverage

This matrix uses existing requirements/scenarios, rather than adding obligations.
Execution references C1–C9 refer to the task's implementer record unless expressly
identified as the primary reviewer's focused rerun. The validator inspected actual
source/assertions and did not independently rerun runtime suites.

| Requirement / scenario | Source, consumers and proof assessed | Result |
| --- | --- | --- |
| REQ-030 / 1 | `mcp/discovery.rs` authoritative operation catalog and exact direct shortlist; handler list/direct/facade routing; MCP discovery assertions cover ordered 10/11 tools, full eligible browse/page, exact schemas and invalid cases. C1/C6. | PASS |
| REQ-031 / 1–2 | Public envelope resolves visible operation and effect then selected-schema validation and existing typed domain adapters; facade/probes excluded from catalog. Domain reviewer traces scoped gateway/principal/verification/Experiment/query owners, tenant refusals and lifecycle. C1; accepted early refusals are documented. | PASS |
| REQ-032 / 8 | Architecture/contributor guidance chooses journey surfaces and documents generic-write approval limitation; docs/guide and Rust/Python/TS/CLI consumers use current envelopes. Real-server proof and generated checks recorded C1/C3–C7/C9. No new language bindings need exports. | PASS |
| REQ-033 / 3 | Exactly three fixed definitions or zero for no selection; real prepared-request growth test and units keep initial exposure invariant and selections searchable. C1/C2 plus primary focused rerun. | PASS for fixed exposure; result limits assessed below |
| REQ-033 / 4–5 | Run/Artifact and controlled external paths consume actual predecessors and use the same selected controls; real records/media and exact external pins covered. Available external output schema is lost. C1/C3/C7. | FAIL — FIND-TASK-009-2 |
| REQ-034 / 4–6 | Shared metadata/schema mechanics retain one Dispatch execution owner; exact identity/accepted authority/source revocation and bridge exclusions traced; one underlying record and typed delivery preserved. Existing real journeys and pure negatives C1–C3/C7. | PASS, except concurrency preservation belongs to REQ-035 below |
| REQ-035 / 6 | One spend before parse, bounded envelope/nested inputs and no doubled invocation; search/describe miss result ceiling and spawned builtins lose blocking permit retention. C2/C3 tests miss those actual boundaries. | FAIL — FIND-TASK-009-1 and FIND-TASK-009-3 |
| REQ-034–035 / 7 | Real adapter fixtures cover Anthropic, Responses, Gemini and existing OpenAI Chat path; journal continuation retains complete invocation/result/media, rediscovery and no replay; recovered publication proof retains replay anchor. C2/C3/C8. Full TASK-007 compaction remains excluded. | PASS |
| Applicable repository invariants / all | Tier ownership, generated schemas, shared mechanics and selected surfaces supported by repo report and source; explicit rustdoc gate incomplete. | FAIL — FIND-TASK-009-4 |

## Coverage and verification limits

Selected expertise is sufficient: primary acceptance; domain/security for public
and hosted permissions/tenancy; invariant reviewer for concurrency, tracked tasks,
cancellation, failure propagation and continuation; repo/maintainer reviewer for
new shared abstraction, cross-tier rules, SDK consumers and documentation. A
separate system/maintainer reviewer would duplicate these concrete assignments.
No production SQL/schema migration warrants a separate SQL reviewer. No missing
selected report or unresolved contract ambiguity remains.

Recorded full lane counts were not independently reproduced. The primary's
single existing growth test rerun is additional executable corroboration;
schema loss and permit loss are source-established defects, and rustdoc is a
content-established mandatory violation. Required closure proof should be
focused on these owners and affected boundaries. Existing valid proof can carry
forward where corrections do not alter it.

Maintainer-authorized deletion of SDK profiling/capacity-driver tests is not a
finding. No replacement profiling suite, historical RED, live model/GitHub run,
source UI TASK-008 completion, branch merge, or further Experiment authority
revision is required to remediate these findings. The approved discovery design
and task ordering remain intact.
