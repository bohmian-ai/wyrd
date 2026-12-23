# TASK-002 R1 independent closure validation

Fixed candidate `571d0e4c242d90896fa9c7c475152a149627cd34`; remediation baseline
`a7338de8c08ca55fe88c287f2ec573bb2e74a620`; prior candidate
`5f1b600a656332403d2a8639998e25a6105d8c71`; original base
`12c424aeb439ed209a5df845d7bf772ad8410486`. Reviewed supplied approved spec
revision 9 REQ-010/013, original task, prior verdict/validation, and supplied R1
task/evidence. HEAD still identifies the fixed candidate. Only this report was
written by this validator; source and supplied authority were left unchanged.

Read the actual baseline-to-candidate remediation diff and the prior-candidate
affected paths. Relevant original selection, hosted conversion, registration and
session owners were unchanged between the prior candidate and remediation
baseline; the intervening Rust SDK additions expose Experiments and do not alter
the reviewed tool contract. TASK-003 changes remain outside this focused review.
Prior source-backed acceptance proof for direct dispatch, accepted authority,
tenant/credential/workspace controls, recording/digest bounds and connection reuse
is carried forward with its original limits. CodeGraph preceded source tracing.

## Closure and acceptance matrix

One matrix reconciles prior findings and the affected requirements. PASS is
bounded to the stated claim. C_* refers to exact commands and supplied candidate
evidence in the R1 task; fresh review commands/results are in verification.md.

| Existing obligation / finding | Independent source and assertion check | Result |
| --- | --- | --- |
| REQ-013 mixed content / FIND-TASK-002-1 | Hosted `Invocation::remote` uses `remote_output` (`tools.rs:1088`), retaining independent text beside structured content and typed media, while avoiding the protocol's duplicate serialized structured block. Unit C_REMOTE checks value/media and error behavior; real registered-source journey checks REMOTE_NOTE, cells and native image in the outgoing provider request. Shared journal/session content paths remain covered by session tests. | CLOSED / PASS |
| REQ-010 exact-source union / FIND-TASK-002-2 | `AgentSpec::selected` merges the same explicit exact version; `McpSelection::required` deduplicates names and whole-catalog selection dominates narrowing. Unit test checks disjoint, overlapping, whole catalog and competing identities; hosted exact-source union journey checks each definition once and exact recorded UID. | CLOSED / PASS |
| REQ-013 continued call/result linkage / FIND-TASK-002-3 | `SessionExchange` stores native assistant message and all results in one append; `seed_session_recent` restores them together. Actual continued Chat request assertions check assistant c1/c2 declarations, matching results, failed-result text, cells and native image. Specialist coverage includes adapters and interrupted exchange storage. This fixes the original orphan-result defect; the newly introduced failure-status loss is separately retained below. | CLOSED original defect / FAIL affected error semantics (FIND-10) |
| REQ-010/013 exact UID and revocation / FIND-TASK-002-4 | `ExternalMcp::registration` compares supplied UID with the tenant exact name/version row before connection-cache lookup or transmission. Real delete/redeclare journey asserts UID changes, A's attempt makes no call to B, no second content, refusal recorded against A, later binding names B, A's grant cannot reach B, and All can. Existing deletion-only/pinning proof remains applicable. | CLOSED / PASS |
| REQ-013 public names / FIND-TASK-002-5 | Rust SDK root exposes BuiltinTool, ExternalTool, ToolId; SDK-only root test matches typed external records and built-ins. TS root exports ToolSource/ToolId/ExternalTool and public-package type assertions consume records. Public SDK contract is nameable; no unused extra shared-client export layer is required. | CLOSED / PASS |
| REQ-010/013 language journeys / FIND-TASK-002-6 | Python and TS real WyrdTestServer/Postgres journeys author/select/register/execute and use public `Execution.details` via existing support helpers. Assertions check exact UID/upstream tool/Card version, delivered content/bytes, and another-tool grant denial with zero upstream calls/content. Controlled MCP fixtures implement real handshake/discovery/calls, not disconnected contract-only mocks. C_PY/C_TS supplied executions pass. | CLOSED / PASS |
| Mandatory original Rust method docs / FIND-TASK-002-7 | All three ToolId conversion/comparison methods now explain unchanged identity and built-in/external comparison invariants. Documentation alone needs no runtime test. Newly added session proof helpers have a separate documentation finding below. | CLOSED / PASS original scope |
| REQ-010 later attempt/recovery / FIND-TASK-002-8 | Real hosted journey uses one retryable execution: first attempt retains v1 and old definitions after v1.1/catalog growth, undecodable response causes attempt 2, and details records show first@1.0.0 then second@1.1.0. Queued execution is stopped after v1.2 registration, lease expired through existing fixture, replica completes attempt 2, and details records third@1.2.0. No settled record is claimed for the stopped attempt. | CLOSED / PASS |
| FIND-TASK-002-9 benchmark | Maintainer explicitly waived benchmark work for this packet and R1 on 2026-11-23. Historical finding is not actionable; no performance measurement or claim is inferred. | WAIVED |
| REQ-010 per-attempt authority alignment | Architecture Agent paragraph, original task metadata/scenario, ToolSource rustdoc, authored Python stub and generated TS projection now say re-resolve on later attempts/recovery. Generated comment changes trace to the Rust owner; supplied codegen check passes. | PASS |
| Unchanged REQ-010/013 controls and internal/public dispatch | Prior validation's direct shared handler, normal authenticated public MCP, accepted Caller, per-call permission/audit, tenant/credentials/workspace/limits, connection reuse, typed record/digest and JSON bridge limitation proof remains applicable. Remediation reuses these owners and introduces no extra durable pipeline or waits. | PASS within prior disclosed proof limits |
| New exchange failure semantics / FIND-TASK-002-10 | Failed results now persist, but their success flag does not. Replay hardcodes success, and Anthropic serialization therefore marks the failed result as successful. Independently source-confirmed specialist finding. | FAIL |
| Mandatory changed-item docs / FIND-TASK-002-11 | New/materially changed RecordingProvider constructor, request inspector and send helper lack required item/panic/error documentation. Independently confirmed by session specialist. | FAIL |

## Retained findings

### FIND-TASK-002-10 — REGRESSION — continued failed result becomes successful

**Session specialist proposal independently CONFIRMED.** REQ-013 requires session
continuation and preservation of existing error semantics. A supported Agent
using Anthropic calls a tool that fails, completes its run, and continues the same
session. The live loop has the correct `ConversationTurn::ToolResult { ok: false,
... }`. At `crates/skald/skald-agent/src/loop_runtime.rs:738–756`, the new exchange
storage copies call ID, content and media into `SessionTurn` without `ok`;
`SessionExchange.results` (`session.rs:70–74`) consequently cannot retain it.
Replay through `seed_session_recent` uses `session_turn_to_conversation_turn`,
whose Tool branch (`session.rs:179–184`) unconditionally sets `ok: true`.
`request_builder.rs:138–146,468–471` consumes this flag and emits Anthropic
`tool_result.is_error = false`, although the original failed result was
`is_error = true`. The continued conversation also reports success incorrectly.

This is a concrete supported-provider regression caused by newly persisting
failed results, not hypothetical malformed session input or a request for new
provider support. Existing continuation assertions inspect failure text through
Chat, whose result schema has no corresponding error flag; they cannot detect
the loss. Preserve the result's success/failure status through the existing
session/exchange owner and conversion, keeping existing success-only session
entries readable and never inferring status from error-looking JSON. Prove a mixed successful/failed exchange
replays the original flags and the actual continued Anthropic request retains
`is_error: true` for the failed result and false for the successful one, alongside
the existing valid grouping/media assertions. No second session engine is needed.
No runtime counterexample was executed during review; the producer → storage →
replay → native serialization path establishes the defect independently.

### FIND-TASK-002-11 — VIOLATION — new session proof helpers lack mandatory rustdoc

**Validator proposal independently CONFIRMED by session specialist.** Root
AGENTS and `agent_docs/rust.md` require rustdoc on new/materially changed items,
including private test helpers, with Errors/Panics where applicable. At
`crates/skald/skald-agent/tests/integration/session_journal.rs:864`,
`RecordingProvider::new` now initializes retained request state but has no item
docs. The new `last_messages` at line 872 has a summary but no `# Panics`, despite
lock/serialization `expect` and explicit panic for absent/wrong-dialect requests.
Materially changed `Provider::send` at line 894 records each request and can
return exhausted-response errors or panic on the request lock, but has no item
docs. The new recording field itself is documented.

The original FIND-7 methods are fixed; this is a new, bounded mandatory-doc gap
introduced by the remediation's proof helpers. Add only the helper workflow and
relevant error/panic documentation. No runtime changes, tests or broad historical
documentation cleanup are required. This is retained because the repository
expressly makes changed-item rustdoc a merge condition, not as optional style.

## Evidence, TDD and recommendation

Fresh coordinator executions on the fixed candidate pass three provider/session
selectors, two source-selection contract selectors and four real hosted MCP
journeys (mixed content, replacement, exact union, retry/recovery). Exact nextest
IDs and commands are in verification.md. R1 supplied evidence also reports
C_REMOTE, Rust public-root test, Python journey, all 134 skald-agent tests and
affected fmt/lints/deps/codegen/Python/TS checks passing. TS journey ran on
`364a6a76f`; later TS changes only a generated doc comment, so its behavioral
execution remains applicable. These supplied executions are not represented as
fresh review reruns. No reviewer Cargo runs were made by this validator.

Historical **TDD: VIOLATED** remains: original contract/executor/SDK/pinning work
was not consistently test-first, and R1 added the SessionTurn.exchange field
before valid RED. R1 valid RED claims for UID replacement, text preservation,
continued request and exact union are preserved; later green runs do not repair
the disclosed process history. No retroactive RED or unnecessary production
changes are required.

Selected independent session coverage is necessary for the materially changed
public memory grouping, native adapters, failure/cancellation and replay. Its
[report](task-review-session.md) is incorporated for that boundary; this validator independently traced
the retained status defect and specialist independently checked the helper-doc
proposal. Other prior specialist evidence is carried forward, not rerun as broad
discovery. No separate SQL/storage review or TASK-003 audit is warranted by the
bounded remediation delta.

Recommendation: **FIX_REQUIRED** for FIND-TASK-002-10 and FIND-TASK-002-11.
Findings 1–8 close their original correction scopes; 9 remains WAIVED. One small
follow-up at the session result owner plus its proof-helper docs completes the
remaining boundary. No new product requirement, source fix, commit or push was
made during this review.

Skipped broad rediscovery, full journey suites and waived benchmarks. The two
retained gaps prevent acceptance despite the focused green executions.
