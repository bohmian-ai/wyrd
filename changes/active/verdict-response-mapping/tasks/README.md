# Native decision and citation verification tasks

Contract: [SPEC-verdict-response-mapping revision 7](../spec.md). The maintainer
approved the original contract on 2026-11-18 and the test-only TASK-004 supplement
on 2026-11-19, then approved the full citation proposal and new TASK-005 with
TASK-004 carryover. Earlier native-provider work remains delivered; the revised
citation policy is explicit in REQ-016–018. The maintainer additionally approved
the workspace-evidence implementation in REQ-019–020 and requested the same
TASK-005 be revised. Planning does not
execute tasks. The [finalized design](../design/notes.md)
and its supplements explain the selected approach.

## Delivery order

| Task | Delivered user outcome | Dependency output consumed |
|---|---|---|
| [TASK-001 — Jev verdict checks](TASK-001-jev-verdict-checks.md) | Author, validate, execute and inspect a Jev check using typed questions and any leaf policy across the three SDKs and existing agent-facing surfaces. | Existing native Jev transport, gateway deployment, authoring graph and result recording. |
| [TASK-002 — Multiple questions](TASK-002-multiple-question-verdicts.md) | Ask multiple questions once and inspect one explained aggregate verdict. | TASK-001's typed authoring, leaf conversion, graph validation and captured result path. |
| [TASK-003 — Gemini Decisions](TASK-003-gemini-decisions.md) | Use that same workflow through native Google Decisions, including its gateway operation and native media input. | TASK-001's provider-response facade and TASK-002's aggregation and SDK policies. |
| [TASK-004 — Provider verification smoke](TASK-004-provider-verification-smoke.md) | Superseded; preserves the approved example shape and implemented baseline. All unfinished work belongs to TASK-005. | Existing smoke implementation; no completion claim. |
| [TASK-005 — Citations, workspace evidence and provider smoke](TASK-005-optional-citations-and-provider-smoke.md) | Preserve a usable judgment when optional references are invalid, expose rejections, enforce explicit requiredness, search/read original evidence through existing workspace tools and issued references, and finish the same example against mocks and live providers. | TASK-003's complete provider path and TASK-004's committed smoke/mock/fixture implementation; no dependency on TASK-004 being complete. |

Each task includes its required SDK projections, validation, capture, generated
contracts, documentation and connected tests. The split follows independently
observable outcomes and actual dependencies, rather than wire/SDK/test layers.
J5–J7 evidence, authoring errors and response failures accompany the task that
introduces the behavior; they are not a later testing task. J8 regressions remain
with each affected owner. The acceptance entries in each task are the live
implementation evidence record; do not create another obligations ledger.

## Verification ownership

Task execution runs the smallest focused tests first, then the affected owner
checks. Add actual test locations and exact commands before each new scenario's
RED run; no new test names or selectors are prescribed by this plan. Provision
repository Postgres with `scripts/postgres/with-test-postgres.sh` and the owning
task's migration/setup recipe, not production credentials. Keep Cargo-backed
commands sequential in the shared checkout.

The approved capability is SDK authoring itself: its tests must actually call
the Prompt/question/transform constructors, as existing authoring journeys do.
Keep file-authored equivalents as checked-in fixture Cards and compare their
meaning through public declarations. Do not replace the constructor journey
with YAML-only registration, construct YAML strings in tests, or parse SDK
results as raw JSON. Exact upstream JSON assertions belong at the external
provider mock or native gateway seam. Use public result types and existing
flush/wait/read controls for recording proof.

At integrated change review, exercise the completed capability with the full
`verify:rust-sdk`, `verify:python-sdk`, `verify:typescript-sdk` and
`test:gateway:journey` lanes. Include the MCP/HTTP/CLI declaration, execution and
inspection proof in their existing owners; gateway administration alone does
not establish the transformed-verdict contract. Include affected served OpenAPI
and runtime MCP catalog checks, codegen, dependency boundaries and docs/example
checks. Reuse already-run equivalent coverage instead of running a broader
aggregate as an additional checklist. No whole-repository `gate` is prescribed.

Across all three tasks, review must enforce the spec's
[SDK/server allocation constraint](../spec.md#sdk-and-server-allocation-review),
not just the provider transport pattern. Before changing authoring, inspect its
existing shared captures, lazy Prompt/reference derivation and native-view
ownership. Record reuse and any added large copies/allocations/serialization in
the task's existing scenario evidence. If a change affects those paths or
inspection cannot establish preservation, compare the affected authoring workload
before/after on the same host with existing tools. Include construction,
attachment and graph operations actually changed, representative Prompt/question
sizes and shared reuse, allocation volume/bytes and retained memory as observable,
relevant timing and tool limitations. Server-only or verify-only throughput is
not proof of SDK authoring allocation behavior. No unconditional extra benchmark
suite, dependency or arbitrary numeric threshold is required.

Gemini Decisions review must explicitly verify REQ-004's provider-pattern
parity, using Jev's native typed contracts and provider path as the reference.
TASK-003 names the existing owned/borrowed wire contracts, validation/body
forwarding, native dispatch and shared transport owners to compare. Neither
functional verdict journeys nor aggregate benchmarks substitute for that source
and contract evidence.

Every implementation review returning PASS on a hot-path change must include
the sanctioned-wait inventory. Earlier task reviews used revision 2 without an
unconditional L1 obligation; that history does not waive the current maintainer
rule for TASK-005's new runtime work. TASK-005 requires a full clean
`bench:l1:verification` VALID comparison, as recorded in revision 6. Planning
runs neither benchmarks nor runtime tests. No new waits, migrations or
dependencies are authorized. Native mocks make no performance claim.
