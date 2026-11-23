# Native decision verdicts and workspace evidence

- Change: `verdict-response-mapping`
- Specification: `SPEC-verdict-response-mapping`, approved revision 7
- Completed: 2026-11-20
- Completion target: `b149e29216f53d18e9a4e436b03a41c80cedcc97`.
  The maintainer confirmed all tasks approved and directed completion without
  final change review. TASK-005's final remediation review returned PASS at
  this target; no whole-change reviewed target is claimed.
- Delivery reference: not supplied

Authors can use Jev and Gemini Decisions as ordinary verification judges,
declare how their native answers become a verdict, and inspect the answers
behind that judgment. Direct-Verdict judges can search mounted evidence and
cite returned original-source references. An otherwise valid judgment survives
an unusable optional citation while exposing the rejected reference.

## Shipped behavior

- Ordinary Prompt constructors in Rust, Python and TypeScript accept shared
  context and typed, native or mixed Noul, Choice and Score questions. Native
  provider contracts survive declaration and graph read-back. Python's typed
  models use the optional Pydantic extra; dictionaries do not require it.
- Agent checks declare `verdict_transform`: explicit Choice outcomes,
  probability thresholds and polarity, a scalar Score comparison, or flat
  `all` aggregation over unique selected questions. One native invocation
  produces one canonical verdict. Failure wins over inconclusive, then pass;
  every selected answer is validated before accepting the result.
- Google Decisions uses `provider: google, format: decisions`, the gateway
  `decisions` capability and `/v1/decisions`, and native upstream
  `/v1beta/decisions`. Text and native Content/media inputs reuse existing
  binding, authorization, admission, transport and retry owners. Native usage,
  confidence and answer semantics remain distinct from Jev.
- Construction checks self-contained constraints; assembled graph validation
  catches locally knowable question/policy mistakes. Registration resolves
  unavailable references authoritatively before invocation. Invalid answers,
  provider refusals and infrastructure failures remain errors, not judgments.
- Generated reasons describe the observed answer and policy. Selected native
  answers and aggregate question results occupy existing captured `actual`,
  with exact version/provenance and existing capture, redaction and tenant
  controls. Rust, Python, TypeScript, HTTP/MCP, schemas, docs and examples
  project the same contract.
- Direct-Verdict checks default `citations_required` to false. Invalid canonical
  references are reported separately without changing a usable optional
  judgment. True requires at least one accepted citation for any judgment;
  otherwise the existing inconclusive check-error path applies. Whole-source
  references need no locator. Native transforms refuse required citations.
  Code checks retain optional citations. Historical precise results remain
  readable without implying their references were revalidated.
- Existing fs.search/fs.read accept `view: file | evidence`, default file;
  fs.list reports evidence availability. Evidence views return original-source
  metadata and issued references, with explicit cuts, unsupported views and
  failures. fs.extract retains its JSON output and registers original-source
  provenance. Writes invalidate stale derived views; already issued references
  remain pinned to their original source.
- Workspace-enabled named-Verdict checks using search/read select
  `{reference: string}` citations. The executor resolves them before attempt
  teardown and records canonical citations. Invented, foreign or expired IDs
  remain invalid model output, even with optional citations. Registered views
  and active readers share one admitted evidence-unit owner; invalidating a
  view cannot release capacity still held by a reader, and final release
  returns the charge once.
- One visible Python example verifies one Service with five named requirements
  through OpenAI, Anthropic, Gemini generation, Jev and Gemini Decisions.
  Both native mocks and explicitly selected live providers passed. Decisions
  judges a real photograph; the live OpenAI judge searches evidence, ignores
  a misleading overlapping passage and cites the relevant returned reference.

## Invariants and decisions

The policy belongs to the versioned Agent check, not an Agent action or provider
configuration. Skald decodes native responses; Vala transforms the retained typed
response in memory without a second model call or serialize/reparse adapter.
Without a transform, the ordinary direct-Verdict contract applies.

Explicit policies avoid inferred label meaning, implicit confidence gates and
arbitrary JSON-path transforms. Gemini Decisions follows Jev's owned/borrowed
wire-contract and body-forwarding conventions, preserving existing shared
transport and authoring ownership instead of introducing another runtime.

Evidence discovery extends existing workspace tools and extractor/reader
owners. References are bounded and attempt-local; only canonical citations
persist. A valid reference proves source/location existence, not semantic
support. Transient evidence failures keep their infrastructure behavior rather
than becoming rejected references. Precise provenance is emitted only where
original coordinates are known; lineage alone permits whole-source citations.

The change adds no dependency, migration, result table, search service, runtime,
correction loop or synchronous result/audit write. Existing tenant permissions,
resource admission, capture controls and asynchronous recording remain owners.
No new PostgreSQL, Scribe, object-storage or Vault hot-path wait was recorded.
The existing single batched pinned-evidence validation read moved from
`validate` to `classify` and remains once per check.

## Approved revisions and limits

Revision 1 approved native transforms and the original eight journeys.
Revision 2 withdrew the original clean L1 benchmark obligation. Revisions 3–5
added and simplified the readable five-provider mock/live example, including
shared canonical Choice labels. Revision 6 added optional/required citations
and rejection metadata. Revision 7 added workspace evidence and attempt-scoped
reference selection. TASK-004 was superseded; TASK-005 carried its unfinished
example proof alongside the citation and workspace work.

The maintainer later consolidated TASK-005's remaining scenarios around
retrieval, derived provenance, attempt ownership and the provider example,
without changing revision 7's behavior. The maintainer also withdrew its clean
`bench:l1:verification` run and separate held-out retrieval experiment on
2026-11-19. The benchmark stopped before measurement and produced no record.
The live evidence-reading example replaced the experiment: one case and one
model establish live tool use, not general retrieval quality or throughput.

Historical production-before-test violations remain disclosed for affected
SDK journeys and citation/workspace scenarios. Later passing tests and owner
acceptance do not establish historical test-first execution. The final
ownership remediation records behavioral RED followed by GREEN. Constructor
allocation evidence has Rust-only scratch-harness and managed-heap limits;
resource tests do not claim complete workspace/RSS accounting. Scenario-8
attempt-boundary coverage retains its focused-proof limits.

## Acceptance closure

These are recorded implementation/task-review results, not completion reruns.
The maintainer accepted the tasks; final integrated review and its broad
SDK/gateway qualification were expressly skipped.

| Obligations | Recorded evidence |
| --- | --- |
| REQ-001–003, 005–008, 011, 013; J1/J3/J6 | Three-SDK Jev constructor, validation, native request and policy journeys; shared contract/lowering and transformer tests; typed/mapping equivalence and corrected declaration proof. |
| REQ-009–010, 012, 014; J4/J5/J7/J8 | Jev aggregate journeys in all SDKs; native selected-answer errors; retained full/hash breakdown and provenance; foreign-tenant refusal; MCP policy execution/read-back. TASK-002 records 16 Rust, 31 Python and 31 TypeScript Jev journeys and 1,176 owner unit tests passing. |
| REQ-004 and Google portions of REQ-001–014; J2 | Native Decisions gateway/SDK text and media journeys, capability/auth refusals, compact/decoded body validation, Google-specific answer/usage capture, served contracts and example. TASK-003 follow-up accepted provider-pattern parity and closed the withdrawn benchmark finding. |
| REQ-015; J9 | `test:verification:smoke` passed; the focused live five-provider test passed in 8.5 seconds. Shared-mock consumers recorded 140 passes and two skips; two installed-CLI bootstrap cases needing the production UI build were not run. |
| REQ-016–018; J10 | Optional/required, whole-source, precise, mixed and rejected-reference journeys across SDKs; MCP read-back, hosted pinned-source tests, historical-result decoding and UI accepted/rejected lists. Recorded slices include 67 Python, 60 TypeScript and 81 UI tests passing. Format-specific scenario coverage retains its stand-in-fixture limitation. |
| REQ-019–020; J11 | Connected Python artifact/search/read/extraction journeys; Rust/TypeScript/MCP reducer regressions; provenance, invalidation, resource-admission and reference-lifetime owner tests. Final TASK-005 remediation independently passed six focused Workspace tests and closed the retained-reader charge finding; prior findings remained closed. Broader candidate records reported 48 hosted tests, format and lint success. |
| Public projections and constraints | Recorded targeted format/lint/type, N-API, codegen, dependency, docs and served OpenAPI/MCP checks; source-based shared-owner/allocation and wait inventories. No fresh whole-change qualification or benchmark VALID result is claimed. |

## Current owners and proof

- Architecture: [Prompt and Verifier](../../../architecture/wyrd-design.md),
  [Bifrost output ownership](../../../architecture/bifrost-design.md#storage-format-and-variant),
  [security boundaries](../../../architecture/wyrd-security-posture.md#trust-boundaries).
- Contracts and conversion: [verification contracts](../../../crates/wyrd-spec/src/verification),
  [native Prompt builders](../../../crates/skald/skald-prompt/src/builder.rs),
  [Verdict transformation](../../../crates/vala/vala-verify/src/blocks/transform.rs).
- Runtime: [gateway ingress](../../../crates/wyrd/wyrd-server/src/components/gateway/ingress.rs),
  [workspace evidence](../../../crates/wyrd/wyrd-server/src/verification/hosted/workspace.rs),
  [workspace tests](../../../crates/wyrd/wyrd-server/src/verification/hosted/workspace/tests.rs).
- Connected journeys: [Rust Jev](../../../sdks/wyrd-sdk-rust/tests/integration/gateway_jev.rs),
  [Rust Decisions](../../../sdks/wyrd-sdk-rust/tests/integration/gateway_decisions.rs),
  [Python evidence](../../../sdks/wyrd-sdk-python/tests/integration/test_verifier_building_blocks.py),
  [TypeScript evidence](../../../sdks/wyrd-sdk-ts/wyrd/tests/integration/verifier-building-blocks.test.ts),
  [MCP](../../../crates/wyrd/wyrd-mcp/tests/bifrost/mcp/verification.rs),
  [five-provider example](../../../sdks/wyrd-sdk-python/tests/smoke/test_verification_providers.py).
- Maintained guidance: [Verifier reference](../../../docs/src/content/docs/reference/verifier-card.md)
  and [gateway example](../../../examples/gateway-setup).
