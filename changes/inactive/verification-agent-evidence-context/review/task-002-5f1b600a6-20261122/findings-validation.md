# TASK-002 independent findings validation

Reviewed base `12c424aeb439ed209a5df845d7bf772ad8410486` to fixed candidate
`5f1b600a656332403d2a8639998e25a6105d8c71`, supplied approved revision 8
REQ-010/013 and original TASK-002. Read the four completed discovery reports,
their assertions and execution disclosures, subject.md and verification.md.
Used CodeGraph before source tracing. No production changes or Cargo executions.

The later HEAD `97925bd368ed87445c2427f4a61b1f873b736033` is not the candidate.
The coordinator established identical supplied spec/task fingerprints; I independently
checked its diff against the candidate across crates, SDKs, fixtures and docs is
empty. The earlier discovery interruption is withdrawn; all four selected
reviewers subsequently completed their boundary reports. This is sufficient
correspondence for this fixed-content review, not permission to change source.

## Retained findings

### FIND-TASK-002-1 — INCORRECT — mixed remote results lose text

**B-01 CONFIRMED.** REQ-013 expressly preserves text, structured data and image
content together. At `crates/wyrd/wyrd-server/src/verification/hosted/tools.rs:519–543`,
`Invocation::remote` collects text and image blocks, then uses
`structured_content.unwrap_or(Value::String(text))`. A successful MCP result
with independent explanatory text and structured cells therefore drops the text.
`ToolOutput`, Dispatch, conversation and journal consumers receive only that
chosen value plus media; no unchanged consumer can recover the text. The real
registered-server fixture and hosted assertions establish cells/image delivery,
but do not assert nonredundant accompanying text. The branch is a source-proven
loss, not merely missing proof or a requirement to support another media kind.

Correct the existing shared result/conversion path to preserve all three
supported content forms, with no second pipeline. Extend registered discovery
and hosted-provider assertions with distinct explanatory text, cells and image,
and check retained journal/continuation content. This is material because omitted
text can qualify the measurement the Agent is judging.

### FIND-TASK-002-2 — INCORRECT — same exact source selections cannot union

**B-02 REVISED to a bounded, unambiguous case.** REQ-010 says selections form a
deduplicated union and true qualified-name collisions fail. At
`crates/wyrd-spec/src/card/agent.rs:329–334`, `AgentSpec::selected` rejects any
second MCP source with the same Card name, before examining exact version or
narrowing. Consider two entries naming the same **explicit exact version**, one
selecting `search_runs` and the other `get_run`, both offered by that registration.
They have disjoint qualified names and identical source identity, yet both
`builtin_tools` and `mcp_selections` fail before hosted binding. Repeating the same
exact source/tool likewise fails instead of deduplicating it. Neither case is a
true collision; refusing it cannot be justified by the existing competing-version
contract assertion. Hosted union assertions cover a source plus `tool_names`,
not repeated source selections.

Combine compatible same-exact-source selections at the existing selection/binding
owner, preserving actual incompatible-identity/name collision refusal. Prove
disjoint and overlapping exact-source union and genuine collision refusal.
No finding here chooses how an omitted version and an explicit version should
interact, permits competing identities to share a qualified name, or invents a
new authoring form. The correction need not solve those additional cases.

### FIND-TASK-002-3 — INCORRECT — continued media result has no originating call

**B-03 CONFIRMED.** REQ-013 requires usable preservation through session
continuation; task scenario 3 makes call linkage observable. The live loop appends
the full assistant message to the in-run conversation, but at
`crates/skald/skald-agent/src/loop_runtime.rs:515–525` persists only its text in
`SessionTurn`. `session.rs:113–163` recreates an assistant text message and the
retained tool result separately. `seed_session_recent` uses that conversion;
`request_builder.rs:130–155,436–453` emits the retained result as Chat role `tool`
with `tool_call_id`, and its image as linked user content. The corresponding
assistant `tool_calls` declaration has been lost. A second session run after call
`c1` therefore sends an orphan tool result. The preceding implementation of
text-only session memory does not waive the newly assigned continuation promise.

The new `tool_media_survives_conversation_journal_and_session_continuation` checks
returned conversation media and journal output; its RecordingProvider at
`tests/integration/session_journal.rs:790` ignores the request. Its green execution
does not falsify this path. Preserve and restore the matching assistant call in
the existing session owner; inspect the actual continued provider request for a
valid call/result group with its cells and image. No new session engine or
provider-network run is needed to prove the request structure.

### FIND-TASK-002-4 — INCORRECT — replacement registration bypasses pinned UID

**DOMAIN-001 CONFIRMED.** REQ-010 fixes the selected Card for each attempt, scopes
permission to its exact UID/tool and requires current revocation enforcement;
REQ-013 retains that exact provenance. Hosted remote dispatch authorizes A/tool
and passes the pinned CardRef, but `crates/wyrd/wyrd-server/src/mcp/external.rs:395–404`
looks up name/version and ignores `card.uid`; `connection:357–364` connects or
reuses the returned UID B. This can send A-authorized arguments to B's endpoint
while recording A.

The triggering lifecycle is supported: `wyrd-sql/src/queries/cards/delete.rs:141`
soft-deletes, `get.rs:20` excludes deleted rows, the identity migration's partial
unique index excludes them, and `components/cards/service.rs:2099,1656` finds no
live exact tuple and allocates a new UID on declaration. Delete A and redeclare
its tuple at another permitted endpoint between bound calls. Existing deletion
journeys omit redeclaration, so their refusal assertion does not protect this
seam. The unchanged registration owner becomes responsible for a new exact-UID
caller in this task; this is not unrelated old API hardening.

Enforce the bound UID at the existing registration owner before cache reuse,
connection or argument transmission, retaining tenant isolation and ordinary
unbound references. Extend the existing two-call journey: old binding refuses
with no replacement call/content and retains A in its refusal record; later
binding resolves B and cannot inherit A's exact grant. No runtime reproduction
was run during review; the full producer/lifecycle/consumer path proves the defect.

### FIND-TASK-002-5 — MISSING — named public identity/source projections

**REPO-1 REVISED for minimum sufficient correction.** REQ-013 requires consistent
public contract projection. Rust SDK exports `ToolCallRecord` and `ToolSource`
at `sdks/wyrd-sdk-rust/src/lib.rs:186–197`, but neither it nor shared-client public
exports exposes `ToolId`/`ExternalTool`. A user cannot name the enum to match the
external variant from an ordinary SDK-only dependency. Type inference or JSON
conversion is not the advertised typed readback contract. TS generated
`card-types.ts` defines the types, but `wyrd/src/index.ts:278–332` omits
`ToolSource`, `ToolId`, `ExternalTool`; package.json exports only `.` and `./otel`.
Python authored stubs already name the relevant wire contracts.

Project the needed named types through the existing public tier/SDK owners and
prove public imports plus typed external-record inspection. Export BuiltinTool
only where needed to consume the enum's public built-in payload; do not widen
exports beyond this contract, add deep package paths or hand-edit generated
definitions. This is a concrete inaccessible public type, not a request for a
preferred convenience alias.

### FIND-TASK-002-6 — EVIDENCE_GAP — Python/TS shipped capability lacks journeys

**REPO-2 CONFIRMED.** Root and nested SDK AGENTS require SDK → WyrdTestServer +
repository Postgres → SDK journeys for shipped capabilities. The changed Python
`tests/unit/cards/test_authoring.py:899` and TS
`tests/unit/authoring.test.ts:162` stop at authored shape; integration consumers
contain no source-selection or exact external provenance assertions. Existing
integration changes accommodate a widened identity rather than exercise the new
capability. TASK-002 explicitly discloses the missing language journeys.

Use focused existing language-owned verifier journeys to author through public
source APIs, declare/execute against the real server, read exact external
identity/Card provenance through SDK details, and exercise bounded refusal.
Record exact results. MCP journeys and Rust structural inspection cannot replace
language boundary proof. No production change is required unless those tests
expose a defect. Existing Rust hosted journey evidence remains usable for its
boundary; combine public-import closure of FIND-5 with appropriate typed readback.

### FIND-TASK-002-7 — VIOLATION — three new Rust items lack required rustdoc

**REPO-3 CONFIRMED.** At `crates/wyrd-spec/src/card/agent.rs:132,138,144`, the new
`From<BuiltinTool>::from`, `From<ExternalTool>::from` and
`PartialEq<BuiltinTool>::eq` methods have no rustdoc. Root AGENTS makes changed
item rustdoc mandatory; `agent_docs/rust.md:235` applies regardless of visibility.
Enum docs and compiler treatment of trait impl methods do not satisfy the
explicit item rule. Add bounded conversion/comparison invariant docs to those
methods. This requires no runtime test or behavior change. Retained solely
because the repository explicitly makes it a merge condition, not as a style nit.

### FIND-TASK-002-8 — EVIDENCE_GAP — retry/recovery rebinding is unproven

**SYS-01 CONFIRMED.** Approved rev8 REQ-010 explicitly distinguishes within-attempt
holding from later-attempt/recovered-run resolution. `HostedTools::open:208–217`
calls `pinned` each time, `AgentExecutor::invoke:447` opens each execution's tool
session, and engine `attempt:1896–1951` creates the later BlockCall. This supports
the intended structure, but runtime ownership across retry/recovery needs
executable proof. Registered-discovery journeys at `verification.rs:3022,3200`
assert within-attempt changes and new invocations, not a later attempt/recovery
of the same execution. The evidence note saying there is no retained cache is
not proof of the required transition.

Extend the existing engine/hosted journey owners with registered v1 → interruption
or retry → changed v2/catalog → same execution's later attempt, asserting offered
definitions and exact recorded provenance use the newly resolved source. Cover
the actual retry and recovered-execution seams; reuse one focused fixture where
possible. No new cross-attempt persistence requirement or production rewrite is
implied. This gap is separate from the source defect in FIND-4.

## Rejected proposals and unsupported extensions

No complete B/DOMAIN/REPO/SYS proposal was rejected. The refinements above reject
broader corrections where proof is narrower: FIND-2 does not settle mixed
omitted/explicit-version composition; FIND-5 does not authorize a general export
cleanup. Distinct source loss, session grouping, UID substitution and union
selection are separate causes, not one generic media/identity finding.

The initial HEAD-movement blocker is rejected after content correspondence was
established. No credential-forwarding defect is inferred from the absence of a
dedicated hosted header assertion: hosted code passes tenant/Card/request to the
existing screened integration-credential owner, and unchanged owner journeys
inspect headers, audience and tenant denial. No actual-provider visual reasoning
claim is required; current tests establish delivery. No external network
performance guarantee or new fixed latency threshold is authorized.

## Reconciled coverage matrix

Rows reference existing obligations/scenarios; PASS is bounded to the stated
claim, not the full task. Exact four fresh executions are in verification.md;
other executions are inspected implementation evidence, not review reruns.

| Existing requirement / scenario | Source and credible proof | Result |
| --- | --- | --- |
| REQ-010 / 1 source forms and built-in selection | AgentSpec/ToolSource, shared authoring, Python/TS tests; source/permission contract selectors freshly pass | PASS for wire/basic authoring; FAIL public names/journeys (FIND-5/6) |
| REQ-010 / 2 union, narrowing, collisions | selected/McpSelection; source+explicit-name journey and duplicate-provider-name refusal | FAIL same-exact-source union (FIND-2) |
| REQ-010 / 2 latest Active/exact version, within-attempt hold | tenant latest query and HostedTools pinned; real registered-discovery C6 v1/v2/catalog assertions | PASS ordinary binding; FAIL replacement lifecycle (FIND-4) |
| REQ-010 / 2 retry/recovered run | AgentExecutor session creation and engine attempt; no executable same-execution transition | FAIL evidence (FIND-8) |
| REQ-010 / 4 selection grants no authority, exact/All, audit | shared typed permission/accepted Caller/audit, C6 refusal/audit and freshly passed exact-scope contract test | PASS ordinary denial/grant; FAIL pinned-UID seam (FIND-4) |
| REQ-010 / 4 current revocation, tenancy, credentials, workspace/limits | per-call registration, TenantConn, integration-credential owner, shared dispatch budgets; C6 deletion and C9 seven source-selected workspace journeys, predecessor external-owner assertions | PASS bounded controls, except replacement refusal/provenance (FIND-4) |
| REQ-013 / 1 direct internal vs authenticated public MCP | Invocation direct owner dispatch, C2 equal domain output and no server-originated requests, normal public transport control | PASS; extra-login absence structural, no dedicated counter |
| REQ-013 / 1–2 reuse and failure propagation | once-per-attempt discovery, shared tenant/UID cache, cancellable external request, scoped timeouts and call errors | PASS structural mapping plus existing owner assertions; no new process shutdown |
| REQ-013 / 3 mixed content and supported provider routes | real remote → hosted Chat fixture; bound internal test; fresh provider/journal media tests pass | FAIL accompanying text (FIND-1); native image serialization itself covered |
| REQ-013 / 3 journal/session and JSON-only limitation | typed JournalEvent/SessionTurn/media; JSON bridge descriptor and built-in-only owner | PASS journal/media retention and explicit bridge limit; FAIL valid continued call group (FIND-3) |
| REQ-013 / 4 typed record, digest/bytes/errors across surfaces | shared Dispatch identity/provenance and value+media hashing; C6/C8 assertions | FAIL UID substitution (FIND-4), public projections/journeys (FIND-5/6); existing bounded digest/refusal semantics supported |
| REQ-013 / 5 scoped local overhead and mandatory hot-path evidence | matched existing names/source smoke records, official reader checked by system reviewer; no numerical claim | Scoped diagnostic measurement supplied; FAIL mandatory full clean L1 comparison (FIND-9) |
| Applicable repository rules | existing owners, no second runtime/recording or misplaced IO/PyO3; changed item docs and SDK journey rules | FAIL mandatory docs/journey gaps (FIND-6/7); retain disclosed gate limits |

## Authority alignment, process, and recommendation

Supplied rev8 and the maintainer-approved outcome expressly settle per-attempt
binding and re-resolution after recovery. Architecture Agent wording at
`architecture/wyrd-design.md:636–639` and task scenario 2 retain earlier
invocation/recovery wording; task metadata still names rev6 while appended
evidence explicitly adopts rev8. This is bounded owner/task alignment to the
already approved outcome, not an unresolved choice of semantics and not grounds
to implement the old recovery behavior. Correct the stale owner text and task
through their existing owners; do not invent another contract in the verdict.

Selected coverage is appropriate: primary behavior owns the complete matrix,
domain covers accepted authority/tenancy/exact UID and outbound credentials,
system covers attempt lifecycle/reuse/failure/waits/performance evidence, repo
covers shipped projections/generated ownership/rustdoc/docs. Separate invariant
or maintainer reviewers are unnecessary: shared state has no new coordination
protocol and the existing concrete owners remain; those checks are explicitly
covered by primary/system/repo. All selected reports are now available. No
mandatory SQL/storage/source-owner specialty is omitted for these bounded seams.

Recommendation from the nine validated findings: **FIX_REQUIRED**, with one
cohesive remediation packet and the matrix above. No implementation or
remediation task was written by this validator. Historical **TDD: VIOLATED**
remains explicit: contract/executor/SDK and later identity/pinning/collision work
was not consistently preceded by valid RED; later mutation checks cannot repair
that history. Do not demand historical RED or production churn to close it.

Only four selectors were freshly executed by the coordinator (two media, two
contracts); broader C1–C9 and gate results are inherited with their stated limits.
Successful existing selectors do not cover the counterexamples above. Final
acceptance still needs candidate-bound required gates and focused closures.

### FIND-TASK-002-9 — EVIDENCE_GAP — mandatory hot-path qualification absent

**Fresh validator proposal independently CONFIRMED by system reviewer in
performance-validation.md.** The coordinator supplied maintainer-approved
repository preference #24, created
2026-11-12: hot-path review PASS requires every added/moved PostgreSQL/Scribe/object
storage/Vault wait mapped to a sanctioned wait, **and** a full clean VALID
`mise run bench:l1:<engine>` compared with the newest same-experiment/same-host
history record; smoke/steps/allow-dirty do not count. System's wait mapping supplies
the first half. Its two smoke measurements satisfy the narrow REQ-013 diagnostic
comparison, but do not satisfy that separately explicit PASS condition.
TESTING's general opt-in scheduling and REQ-013's absence of a fixed numerical
claim do not expressly waive it. The new shared dispatch/content/provider-loop
path is an ordinary verification hot path even for tools returning no media:
`vala-verify/src/blocks/tools.rs:921,968–1004,1023–1033` changes shared admitted
dispatch/result handling, `skald-agent/src/loop_runtime.rs:669–735` changes loop
delivery and `request_builder.rs:124–157` processes every continued result. The
independent focused check confirms applicability and absence of a supplied
explicit waiver. The trigger is presenting this hot-path candidate for PASS;
actual evidence is excluded dirty smoke L2 only, so required qualification is
absent. This alleges no performance regression.

Smallest closure: supply candidate-bound full clean VALID
`mise run bench:l1:verification` and use existing official readers/comparison
against the newest same-experiment/same-host history record, retaining the
sanctioned-wait mapping. Make that history available to obtain the reference;
the independent checker reports it absent from this checkout. No new benchmark
framework, external-network metric, allocation instrumentation or fixed numerical
threshold is inferred. If the full run fails, diagnose the observed failure at
its owner. The rule could only be removed by an explicit applicable maintainer
waiver, not by smoke-only disclosure or a task's narrower measurement mechanics.
