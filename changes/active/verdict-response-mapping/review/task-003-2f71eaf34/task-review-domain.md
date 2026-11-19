# TASK-003 domain review

## Immutable subject and boundary

Base: `de547542f040e18b117f7535bc18f763537aa0f9`.
Candidate: `2f71eaf34ebfb55df74c12da2252ead1855e783f`.
Reviewed the direct `git diff base...candidate`, including the TASK-002 TS fixture correction in the candidate's ancestry. HEAD matched the candidate and tracked source was clean when checked. No `.codegraph/` directory exists.

Authority: approved `changes/active/verdict-response-mapping/spec.md`, revision 1, blob `accc94e551fead37878cbeaf1776d48c43ddf43d`; original `tasks/TASK-003-gemini-decisions.md`; packet `tasks/README.md`; root AGENTS; `changes/spec-driven-development.md`; `agent_docs/maintainer-style.md`; `TESTING.md`; `architecture/wyrd-design.md` Prompt, recording and gateway boundaries; `architecture/wyrd-security-posture.md` trust boundaries, principal attribution, tenant SQL and audit integrity; `benchmarks/README.md`.

Assigned scope: REQ-004 native provider-pattern parity and Google transport/auth/usage/error integration; native gateway ingress, compatibility, authorization and tenancy; added/moved wait inventory and required clean performance evidence. The primary owns complete behavioral acceptance; the SDK reviewer owns authoring allocation evidence and projections outside this boundary.

## Boundary coverage

| Promise | Source and assertions inspected | Assessment |
|---|---|---|
| Native owned/borrowed contracts follow Jev | `skald-spec/src/wire/google_decisions.rs:40` onward uses `wire_contract!` for request, input/content/text/question and nested Noul criteria; compare `wire/jev.rs:26` onward. `GoogleDecisionsRequestView::validate` checks native limits. Native answer and usage are typed and distinct from Jev. Native round-trip/invalid-bound/typed-answer tests exercise these forms. | Source parity established. |
| Existing Google authentication, shared transport and retry | `skald-providers/src/clients/google.rs:111` uses existing `raw::send_raw_text`; `:186` uses existing `send_json_with_retry`, as Jev `clients/jev.rs:102` does. `decisions_url` selects `/v1beta/decisions`; existing `GoogleApiKeyAuth` supplies the sensitive `x-goog-api-key` header and default Google host. No new underlying HTTP client or pool is introduced. Gateway `adapter/http.rs:102` reuses the existing shared transport, credentials and single-attempt Skald policy; gateway engine retries remain authoritative. | Source parity established; provider tests have candidate task execution records. |
| Native request text remains on existing forwarding path | Server `gateway/ingress.rs:714` calls `typed_body<GatewayGeminiDecisionsRequest>` then shared `native_question_call`. Wrapper's borrowed view is `GoogleDecisionsRequestView`, rather than an owned request. Adapter `mod.rs:295,753` reads `RequestJson::view`, overrides only the borrowed model for validation and returns `Prepared::Native`; `http.rs:372` forwards through `NativeBody::to_json` and the shared raw Google path. Existing `RequestJson::view` retains its existing decoded fallback for strings that cannot be borrowed directly. No provider-specific owned-tree validator or serialize/reparse stage was added. | Source parity established. Compact/decoded focused test independently passed. |
| Deployment capability and dialect/provider incompatibility refuse before dispatch | `wyrd-spec/src/gateway/deployment.rs:122` permits Decisions only for Gemini. Adapter checks require both Decisions operation and Gemini Decisions ingress. `operations.rs:498` configures via existing gateway administration, rejects incompatible provider declaration, wrong provider selection and removed capability, and checks the provider call count remains one. Adapter negative tests cover unknown fields, generation config, tools, streaming, bad native forms and cross-dialect calls. | Concrete source and assertion coverage; recorded journey GREEN in TASK-003 scenario 5. |
| Public authentication, permissions, tenant isolation and attribution are preserved | Route registered in existing authenticated OpenAI ingress router at `gateway/ingress.rs:240`; normal `GatewayInvocation::invoke` is the only execution entry. `invocation.rs:683` derives tenant from verified caller, loads tenant snapshot, decides permission, resolves attribution and routes before dispatch. No new tenant SQL or credential resolver exists. `operations.rs:498` proves reader denial, second-tenant model denial and empty captured-call reads, with no additional provider dispatch. Operator-key/caller-token assertions cover outgoing credentials. | Concrete source and assertion coverage; no identified bypass. |
| Native answer, safety errors and usage survive existing owners | Adapter `http.rs:372` returns native text; `complete` retains existing response/capture handling. `Wire::GoogleDecisions` selects typed `GoogleDecisionsUsage` at `adapter/mod.rs:1354`; native input/output counts normalize without changing provider modality breakdown. Provider tests pin 400 safety refusal and one call; SDK `native_decisions_relay_intact` assertions relay native error and ensure the key is absent. `operations.rs:498` asserts native response equality and settled `tokens(310,0)`. | Source/recorded execution support; independent wiremock reruns blocked by socket sandbox. |
| Served OpenAPI includes the actual operation | `gateway/ingress.rs:644` publishes `/v1/decisions`, typed request/response, headers, authentication/permission/capability and unbounded-usage failures. `pg_openapi_contract.rs` additions assert the served route and closed request shape. | Source/recorded execution support. |
| Existing generation and other operation selection remains intact | Gemini chat branch remains; `Wire::of` selects Decisions only when Gemini adapter and Decisions operation coincide. Existing Google generation routing is retained; TASK-003 scenario 7 records the full gateway journey lane, including existing provider cases. | No supported-use regression identified in assigned scope. |
| Required performance qualification | `spec.md:358` and `tasks/README.md:72` require both full clean L1 experiments and same-host history comparisons. TASK-003 contains constructor timing only, no qualifying experiment result or comparison. | Evidence gap DOMAIN-E1. |

## Added/moved PostgreSQL, Scribe, object-storage and Vault waits

The added/moved wait set in this candidate range is empty. This is a source conclusion, not a claim that existing invocation performs no IO.

| Changed owner/path | Added or moved wait | Existing boundary retained |
|---|---|---|
| `skald-providers/src/clients/google.rs:111,186` | None in the four governed categories. New branches await only the existing provider HTTP transport. | Shared provider transport/retry/auth; no database, Scribe, object-storage or Vault lookup added. |
| `skald-agent/src/loop_runtime.rs:239,318` | None. Existing `call_once` invocation/journal sites remain; dispatch predicate and typed answer projection gain a variant. | Existing one-call execution and journal owners. |
| `wyrd-server/src/components/gateway/ingress.rs:686` | No new/moved internal wait: new handler enters existing `GatewayInvocation::invoke`. | Existing authenticated public-call admission, snapshot loading, permission decisions, capture slot and recording boundaries; no new direct durable write. |
| `wyrd-server/src/components/gateway/caller.rs:340` | None. Native call preparation adds only typed encoding and operation/dialect selection. | Existing governed gateway invocation used by Agent calls. |
| `wyrd-gateway/src/adapter/mod.rs:295,753,1354` and `adapter/http.rs:372` | None. Validation/preparation/usage are synchronous; raw provider HTTP is the only added awaited branch. | Existing tenant snapshot/credential and capture ownership remains outside the adapter. |
| `vala-verify/src/blocks/transform.rs` Google answer branch | None. Typed answer selection and conversion remain synchronous in memory. | Existing asynchronous result/audit staging and reads are unchanged. |
| Contracts, prompt builders/renderers, SDK projections, capture labels | None. Added pure data transformation/variants; no new storage mechanism or migrations. | Existing binding, immutable snapshot and storage boundaries. |

No new wait needs an additional sanctioned-wait exception. The underlying existing permission, snapshot, File/Artifact, admission and recording mechanisms are not silently counted as new waits merely because the new operation reaches them.

## Proposed blocking finding

### DOMAIN-E1 — EVIDENCE_GAP: mandatory full clean hot-path benchmark proof is absent

- Requirement: `spec.md:358` through `:364`, reinforced by `tasks/README.md:72` through `:79`, explicitly apply to a task review touching verification/gateway hot paths. Both `mise run bench:l1:verification` and `mise run bench:l1:gateway` must be full clean runs with verdict VALID, compared with the newest same-experiment/same-host history records.
- Exact evidence location: TASK-003's scenario evidence and final verification paragraph at `tasks/TASK-003-gemini-decisions.md:455` contain no such commands/results, run identities, VALID verdicts or comparison. Its scenario 2 constructor allocation table measures a different boundary and explicitly distinguishes clean hot-path benchmark proof. `benchmarks/history/` is absent in this checkout; no qualifying records were supplied with the user summary. This conclusion does not rely on whether records were committed in the diff.
- Starting condition/trigger: a reviewer considers accepting the new Decisions ingress/dispatch/verdict execution path in this immutable candidate after functional mock journeys pass.
- Expected: actual candidate-bound, clean, full results from both existing lanes, with identities and the required newest same-host comparison available to review.
- Actual: available proof is functional test records plus a scratch constructor microbenchmark, which cannot establish this mandatory delivery gate.
- Consequence: throughput/latency and shared-hot-path regression acceptance remains unproven. This is not evidence that runtime code is incorrect or slower.
- Smallest correction: obtain the full clean verification and gateway L1 results for the final candidate on a quiet host through the existing lanes; record the actual run/host/experiment identities, VALID verdicts, history reference identities and comparisons. If history/results reside elsewhere, make those qualifying artifacts available rather than inventing a baseline. No production change, benchmark framework, dependency or new acceptance threshold is demanded.
- Closure: independently inspect each actual record for candidate/source identity, full clean mode, all required steps and VALID verdict; compare against the newest applicable same-host/experiment history record. Smoke, partial, dirty or constructor-only timings do not close the finding.

## Independent execution and limits

Ran through mise:

```bash
mise exec -- cargo nextest run --locked -p wyrd-gateway --lib -E 'test(=adapter::tests::decisions_forward_natively_and_account_google_usage) | test(=adapter::tests::decisions_compact_and_decoded_bodies_validate_alike) | test(=adapter::tests::decisions_bad_forms_are_rejected_before_provider_io)'
```

Nextest run `7f369ba0-056e-488f-9aa4-bdfc555d27cd`: compilation succeeded; three selected, one passed, two failed at mock-server setup. The compact/decoded validation test passed. Both async tests failed inside wiremock's server builder with OS code 1 `PermissionDenied`, `Operation not permitted`, while binding a local TCP port. No provider request or product assertion was reached in those failures. This environment limitation does not demonstrate an implementation regression and is separate from DOMAIN-E1.

Reviewed the candidate task's recorded focused gateway/provider/OpenAPI/journey commands and their actual source assertions. Did not independently rerun server/Postgres journeys or full clean benchmarks; did not contact the real Google service. Mock fixtures establish protocol and policy handling, not model judgment quality. TDD violations remain as recorded in TASK-003; a successful later rerun cannot repair that history.

No production edits, dependency changes, commits or TASK-002 review changes were made. The assigned source boundary has no proposed implementation defect; acceptance remains subject to independent validation of DOMAIN-E1 and the primary/repository coverage.
