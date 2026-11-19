# TASK-003 independent findings validation

Recommendation: **FIX_REQUIRED**. One retained evidence gap, `FIND-TASK-003-1`. No implementation defect was established by this review.

## Subject and method

Base: `de547542f040e18b117f7535bc18f763537aa0f9`.
Candidate: `2f71eaf34ebfb55df74c12da2252ead1855e783f`.
Approved contract: SPEC-verdict-response-mapping revision 1, spec blob `accc94e551fead37878cbeaf1776d48c43ddf43d`.
Original task: `changes/active/verdict-response-mapping/tasks/TASK-003-gemini-decisions.md`.

Fresh validation read the three discovery reports, the approved contract and task evidence, direct candidate diff, shared consumer paths and representative assertions. Source checks included the Google wire contracts, native ingress and borrowed adapter validation, Google shared transport, shared Rust builder and SDK question extraction, Vala native-answer selection and policy application, existing CheckOutput consumer, typed/native SDK declaration assertions, registered-reference correction and retained full/hash/tenant reads. `git diff --check de547542f...2f71eaf34` passed. HEAD and the approved spec blob matched the pinned identities. No source edits or runtime reruns were performed by this validator.

Applicable authority is root and nested SDK/docs AGENTS, changes/spec-driven-development.md, TESTING.md, agent_docs/maintainer-style.md, architecture/wyrd-design.md Prompt/Verifier/in-memory authoring/recording, architecture/wyrd-security-posture.md trust boundaries, and the packet verification rules. No `.codegraph/` exists.

## Discovery coverage reconciliation

The primary covers the complete requirement set and behavioral consumer path. The domain specialist supplies separate security/tenancy, gateway/native-contract parity, shared transport and wait/performance evidence. The repository specialist supplies the distinct Rust/Python/TypeScript binding, projection, docs/examples and allocation ownership boundary. All selected reports are present. Their assignments cover the materially affected boundaries.

No separate lifecycle/invariant or system reviewer is necessary: the change adds synchronous native variants to existing invocation, recording and result owners, without new persistence, coordination, recovery or lifecycle machinery. No separate maintainer reviewer is needed: shared owner shape and reuse were assessed by the primary and SDK specialist. The borrowed answer view is an internal view over the typed provider response, not a second retained normalized response envelope. This selection does not waive examination of unchanged consumers.

The matrix below reconciles existing requirement and scenario references; it adds no requirements. PASS uses source-backed assertions and candidate task execution records, with the discovery reviewers' actual reruns distinguished below.

| Existing references | Reconciled implementation and proof | Result |
| --- | --- | --- |
| REQ-001/002/013; scenarios 1–2; J1/J2/J6 | Ordinary Prompt constructors delegate to the Rust builder. Typed questions lower through existing shared conversions; native mappings use the selected provider contract. Rust builder assertions pin Google criteria and Score order. Python and TS connected declarations compare typed/native/mixed identities and read-back, then inspect real upstream requests. Optional-extra and export/stub/codegen results are recorded. | PASS |
| REQ-003; scenario 3; J2/J4 | Native Prompt rendering preserves text and JSON context and binds Content/Content-array media through existing conventions. Rust and managed SDK journeys inspect bound native requests; the native media owner test was independently rerun. | PASS |
| REQ-004/014; scenarios 1/5/6; J2/J7/J8, functional/provider parity portion | `wire_contract!` owned/borrowed types parallel Jev; normal ProviderRequest/Response dispatch reaches existing Google auth and shared transport/retry. Native ingress reaches governed invocation. RequestJson borrowed validation and native forwarding preserve the existing body path. Gateway journeys assert wrong provider/capability, readers and other tenants never invoke Google; native usage and safety errors retain their shapes. | PASS |
| REQ-005/011; scenarios 1/2/4/6; J5/J6 | Existing Agent-check policy owner and native question view are reused. Constructor/assembled local checks retain their boundaries. The Rust registered-reference journey proves authoritative refusal, zero provider calls, correction and execution. Exact Verifier policy is inspectable through MCP. | PASS |
| REQ-006/007/008; scenario 4; J3 | Shared policy functions consume explicitly keyed native answers. Google owner assertions cover canonical/custom Choice, confidence retention without a gate, Noul polarities/bounds, and fractional Score. Shared arithmetic tests remain valid because the operator/threshold owners are reused. Hosted Choice/all journeys provide connected consumer proof. | PASS |
| REQ-009/010; scenarios 4/6; J4/J7 | All selected answers are judged before aggregation; a failed member cannot hide an invalid selected answer. Owner assertions and connected journeys cover one invocation, all mixtures, errors and malformed/refused responses. Nonfinite typed values are covered in the owner test because JSON cannot carry them. | PASS |
| REQ-012/014; scenario 4; J5/J7 | Existing blocks/agent.rs forwards the typed final response into the transformer and returns ordinary CheckOutput.actual and provenance. SDK/MCP assertions read after recording, check selected answers/reasons/confidence, policy version and route provenance, enforce full/hash capture, and refuse foreign reads. | PASS |
| REQ-013/014; scenarios 5/7; J8 | Existing served OpenAPI, runtime MCP execution/read-back, CLI deployment administration, SDK exports/generated types and existing journey selectors include Decisions. The file-backed Google example is exercised through a real SDK journey. Existing Jev/direct-Verdict/Google generation proof is retained. | PASS |
| Allocation/ownership constraint; scenarios 1–3/5 | Shared SDK/native question extraction and unchanged capture/attachment/validation/declaration owners preserve existing ownership. New Google input conversion stays at the established boundary. Recorded Rust constructor comparison is limited to its reported workload; no measured managed-heap or whole-graph performance claim is accepted. Source establishes unchanged graph mechanisms, so no additional graph measurement is inferred solely from the new provider name. | PASS within recorded limits |
| Hot-path wait constraint | Domain inventory examines all changed runtime owners and identifies no added/moved PostgreSQL, Scribe, object-storage or Vault wait. Provider HTTP remains on existing transport. Existing snapshot/permission/admission/recording owners remain unchanged. | PASS |
| Mandatory clean hot-path qualification; spec.md:358–364, tasks/README.md:72–79 | No candidate-bound full clean L1 verification/gateway VALID records or newest same-host/experiment comparisons were available. Functional journeys and constructor timings establish different properties. | FAIL — FIND-TASK-003-1 |

The absence of a new typed Score variant in the TS Decisions journey alone is not a blocker: the existing shared TS typed-question path, provider-generic decoder, Google lowering assertions and representative native TS journey collectively cover the changed mechanism. The contract expressly asks representative cases rather than a Cartesian product. This does not waive an independently demonstrated language-specific defect.

## Finding validation

### FIND-TASK-003-1 — EVIDENCE_GAP — mandatory clean hot-path qualification is absent

Disposition: **CONFIRMED**, originating as DOMAIN-E1.

- Authority: approved spec `spec.md:358–364` and packet `tasks/README.md:72–79` require a full clean `mise run bench:l1:verification` and `mise run bench:l1:gateway`, each VALID, with the newest same-experiment/same-host history comparison. This applies to relevant task reviews, not only final change review.
- Evidence location: TASK-003 scenario evidence and its final verification paragraph at `tasks/TASK-003-gemini-decisions.md:455` contain no qualifying run/host/experiment identity, VALID result or baseline comparison. `benchmarks/history/` is absent in this checkout. The user summary supplies functional/check results and constructor measurements only. The existing mise tasks distinguish complete clean history-producing runs from smoke, subset, dirty and diagnostic runs.
- Starting condition and trigger: acceptance of this candidate's changed Decisions gateway/verification hot path following successful functional mock journeys.
- Expected: both actual clean full experiment records, attributable to the reviewed candidate, with their verdicts and required baseline comparisons available for independent inspection.
- Actual: the available evidence does not contain those records or comparisons. The scratch Rust constructor measurement addresses authoring allocations and cannot close the separate mandatory runtime qualification.
- Consequence: required hot-path regression qualification is unproven. No slowdown, incorrect answer or data loss is inferred.
- Smallest correction: make existing qualifying records available, or obtain both complete clean results using the existing lanes on the final immutable candidate and record real candidate/run/host/experiment identities, VALID verdicts and newest applicable history comparisons. Do not introduce a benchmark framework, production change or arbitrary new performance threshold. If required history is elsewhere, supply it; do not invent it.
- Closure: inspect complete clean mode, source identity, step/repetition coverage, VALID judgments and actual same-host/experiment reference selection and comparison. A constructor-only, smoke, partial, dirty or interrupted run is insufficient.

Waiver scope was checked. The committed TASK-001 remediation record at lines 486–508 records a no-measurement override for **that remediation**, and says its clean benchmark evidence remains open for change review. No broader committed waiver applying to TASK-003 was found in the approved spec or TASK-002/003 evidence. The current TASK-003 instruction contains no waiver; the orchestrator confirmed that no other current-session waiver exists. The narrow historical exception therefore does not silently remove TASK-003's explicit gate. This validation does not launch benchmark runs.

No new validator-discovered blocker is retained, so a further focused validation agent is unnecessary.

## Verification and process limits

The primary independently passed eight pure provider/prompt/verdict owner tests. The domain reviewer passed the compact/decoded-body adapter test; two selected mock-server tests failed while binding local TCP ports with PermissionDenied before a product assertion. Those environment failures neither prove an implementation defect nor supply successful runtime proof. Candidate SDK/Postgres/MCP/gateway execution records and their assertions were inspected; this validator did not rerun them, builds, generated checks, broad lanes or benchmarks. No real Google model accuracy claim is made.

Behavioral source and available executable evidence support the functional rows above. Overall acceptance is FIX_REQUIRED because the separate mandatory benchmark proof is missing. TDD compliance remains **VIOLATED**, as recorded for scenarios 1–6's post-implementation journeys and projection proof. Scenario 4's Vala reader RED is separately recorded as test-first; docs/static obligations are not subject to manufactured RED. Later green reruns do not repair that history and no historical RED or production churn is requested.

No code, task, spec, prior review artifact, commit or Git configuration was changed by validation. No source correction is prescribed by the retained evidence-only finding.
