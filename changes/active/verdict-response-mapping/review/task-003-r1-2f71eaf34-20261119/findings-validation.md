# TASK-003 follow-up findings validation

**Recommendation: PASS for the pinned TASK-003 candidate under the maintainer's stated revision 2 exemption.** No active blocking finding remains. Google Decisions follows the Jev struct/borrowed-view pattern and existing Google provider ownership. TDD remains **VIOLATED** for the recorded test-after-implementation scenarios.

## Immutable subject and authority

- Source root: `/tmp/wyrd-task003-review-2f71eaf34-20261119`.
- Base: `de547542f040e18b117f7535bc18f763537aa0f9`.
- Candidate and prior candidate: `2f71eaf34ebfb55df74c12da2252ead1855e783f`.
- Cumulative source: `git diff de547542f...2f71eaf34`, 17 commits. There is no production remediation delta.
- Original task: `changes/active/verdict-response-mapping/tasks/TASK-003-gemini-decisions.md`.
- Prior evidence: sibling `../task-003-2f71eaf34/{verdict.md,findings-validation.md,task-review-behavior.md,task-review-domain.md,task-review-repo.md,TASK-003-R1-hot-path-evidence.md}`.
- Effective contract: SPEC-verdict-response-mapping revision 2 as identified in the current maintainer handoff and live approved history; spec blob `7f00d1a20c96adef2bf02ace58dcfd404102a506`. Its frontmatter still says revision 1; the reviewed revision 2 text and history are uncommitted. This report identifies the exact document rather than silently rewriting it.
- Live task blob: `80ccce32f06b2121e1977aa44327018ae1eb8255`; task README blob: `848af2995455010f29c02d6ebe235533f7c538e6`.

The authority delta removes the clean verification/gateway L1 requirement and dependent task wording only. Provider-pattern parity, focused authoring allocation review, sanctioned-wait inventory, functional behavior, security, recording and proof obligations remain unchanged. The maintainer's current statement supplies the change-specific L1 exception; this report does not infer a general waiver from a task marking itself withdrawn.

Read the task-review skill, root and relevant Python/TypeScript/docs AGENTS, spec-driven-development authority/process rules, maintainer style, Rust/error/agent-surface guides, TESTING.md, and owning architecture sections: Prompt, Verifier, in-memory authoring, recording/eventual consistency, trust boundaries and Bifrost storage/Variant ownership. No CodeGraph index exists in the pinned checkout.

## Independent method and specialist adequacy

Fresh validation read all three original discovery reports and prior validation, checked their source-backed assertions against this same candidate, examined the actual authority delta and finding withdrawal, and independently read the new `task-review-provider-pattern.md`. It did not author that specialist's findings or reuse its conclusion as proof.

The unchanged primary behavior report covers REQ-001–014 and the caller-to-recorded-result flow. The unchanged domain report covers gateway security/tenancy, provider/auth/retry/usage and the wait inventory. The unchanged repository report covers three SDK projections, allocation ownership, contracts, docs/examples and lane membership. All reports remain available and bound to this exact source. The new independent provider specialist reopens the concrete Jev/type-pattern boundary requested by the maintainer. No additional lifecycle/system reviewer is necessary: there is no new production delta, persistent-data owner, coordination or recovery mechanism. The prior primary/domain/repository assignments already cover unchanged consumers and shared boundaries.

## Reconciled coverage

PASS below carries forward unchanged source-backed candidate execution evidence; it does not claim a new full runtime rerun. Detailed original assertion locations and execution commands remain in the referenced reports and TASK-003 scenario evidence.

| Existing requirement / task scenario | Independently reconciled implementation and proof | Result |
| --- | --- | --- |
| REQ-001/002/013; 1–2 | Ordinary Prompt builders and shared question lowering in `skald-prompt/src/builder.rs:605–745`; Python/N-API shared `native_questions<Q>`; TS ordinary Prompt wrapper. Managed SDK journeys compare typed/native/mixed declarations and read-back; optional-extra/export/stub/codegen evidence remains applicable. | PASS |
| REQ-003; 3 | Existing native Prompt binding extends text/Content/Content-array media forms. Rust `gateway_decisions.rs:577`, Python media journey and TS media journey inspect real bound native requests. Original independent native media owner rerun passed. | PASS |
| REQ-004/014; 1/5/6 | Macro-generated owned/borrowed native structs, borrowed gateway validation, normal typed dispatch and existing Google auth/shared transport/retry; native gateway passes through the original body except resolved model. Gateway assertions at `operations.rs:498` pin capability/provider/reader/tenant refusal and no extra provider dispatch. Fresh parity evidence is independently confirmed below. | PASS |
| REQ-005/011; 1/2/4/6 | Existing check-specific policy owner and shared question validation remain authoritative. Rust `gateway_decisions.rs:873` checks local known mismatch, unavailable registered-reference resolution, exact structured refusal, zero Google calls and corrected execution. | PASS |
| REQ-006/007/008; 4 | `vala-verify/src/blocks/transform.rs:299–358` applies keyed Choice, provider-specific Noul bounds/polarity and existing Score operator/scale semantics. Google facade owner test plus hosted Choice/all journeys connect native answer decoding to canonical outcomes. | PASS |
| REQ-009/010; 4/6 | Transformer validates selected leaves before aggregation; typed request/response variants must match. Owner tests cover typed nonfinite values; real journeys cover malformed/refused answers and invalid selected aggregate members. Shared policy arithmetic evidence remains valid. | PASS |
| REQ-012/014; 4 | Existing `blocks/agent.rs:585–605` returns canonical CheckOutput.actual/provenance. Rust `gateway_decisions.rs:445`, managed SDK capture journeys and MCP `verification.rs:1423` read ordinary recorded results with reasons, selected confidence/answers, exact policy/version and foreign-tenant denial. Full/hash assertions exercise unchanged capture ownership. | PASS |
| REQ-013/014; 5/7 | Served OpenAPI, runtime MCP execution/read-back, CLI administration, SDK projections and explicit journey selectors ship the same operation/format. File-backed Google example is journey tested. Existing Jev/direct-Verdict/Google-generation regression execution records remain applicable. | PASS |
| SDK/server allocation constraint; 1–3/5 | Constructors move typed fields and match Jev's construction-time validation flow. Python/TS reuse existing extraction and Prompt attachment/capture/graph owners. Recorded Rust-only constructor comparison has explicit limitations; no measured managed-heap or complete-engine performance claim is inferred. | PASS within recorded limits |
| Sanctioned-wait constraint | Prior source inventory remains valid; independent reads of changed provider/gateway/transform owners confirm no added or moved PostgreSQL, Scribe, object-storage or Vault wait. | PASS |
| Revision 2 L1 acceptance change | Required benchmark obligation was explicitly removed; closure is authority-based, not new measurement. | PASS; prior finding closed |

## Google/Jev provider-pattern validation

The fresh specialist proposes no findings. Its parity claims are **CONFIRMED** by the source and affected callers:

- `wire/google_decisions.rs:40,55,70,155,170,184,215` uses the same `wire_contract!` owned/view mechanism as `wire/jev.rs:23,38,69`, including nested strings and containers. Native response, tagged answer and usage types follow Jev's owned response pattern while retaining Google-specific fields and bounds.
- `GoogleDecisionsRequestView::validate` owns native semantic validation. Gateway `adapter/mod.rs:753` borrows that view, substitutes only resolved model and calls the shared validation owner, as Jev's borrowed checker does. This is not a second hand-written JSON validation model.
- Decisions' gateway branch uses `Target::Native`/`Prepared::Native` (`adapter/mod.rs:295,360`; `adapter/http.rs:372`). Jev's current gateway branch uses `Prepared::Jev` and materializes its typed request (`adapter/mod.rs:361`; `adapter/http.rs:398`). This deliberate difference satisfies REQ-004's existing RequestJson/body-preservation requirement and matches other native passthrough providers. It is not a missing type-pattern projection. Direct Skald Decisions calls still use typed request/response variants.
- Google `send_native` adds an ordinary Decisions match arm at `clients/google.rs:186`, calling the existing `send_json_with_retry`, as Jev and Google generation do. Native forwarding reuses `raw::send_raw_text`; auth, transport, clients and retries retain existing owners. No new per-call client, runtime or alternate provider identity exists.
- `builder.rs:654–730` gives Jev and Decisions the same construction-time native struct → transient validation Value → borrowed-view validation → existing `finalize_prompt` flow. This existing authoring boundary is distinct from prohibited runtime forwarding serialize/reparse.
- The shared Agent one-call path retains the typed final response; Vala matches actual request/response variants and borrows native answers for existing policies. Its temporary AnswerView is not another stored normalized response envelope. Selected native JSON is produced at the already-required CheckOutput.actual capture boundary.

Inspected tests assert native compact/decoded validation equivalence, original-body pointer retention, exact forwarded bytes after model resolution, typed answer/usage decoding and before-IO refusal. Together with the prior candidate-bound execution records, this is credible structural and behavioral proof. A full runtime throughput claim does not follow.

## Prior finding closure

### FIND-TASK-003-1 — EVIDENCE_GAP — closed by withdrawn requirement

Disposition: **REVISED / CLOSED**. The prior finding correctly identified absent mandatory clean L1 verification/gateway records under revision 1. Revision 2 explicitly removes that obligation for this change, and the prior remediation task is marked withdrawn. The remaining wait inventory and focused allocation obligations were not removed and are separately satisfied above. No implementation defect or observed slowdown was established previously or in this validation. No benchmark result, VALID verdict or history comparison is claimed. No new remediation task is needed.

No new blocking finding was discovered. There is no finding newly proposed by this validator that requires another independent source check.

## Verification limits, process and final identity check

This validation ran `git diff --check de547542f...2f71eaf34` successfully and confirmed candidate HEAD and tracked source were unchanged. It ran no Cargo build, runtime test, benchmark or live Google request. The original review independently passed eight provider/prompt/verdict owner tests and the compact/decoded gateway validation test. Two original wiremock reruns stopped at local TCP bind PermissionDenied before product assertions; the task's candidate journey executions supplied their inspected connected proof. Runtime proof is therefore carried forward explicitly, not represented as freshly repeated.

The constructor numbers are recorded Rust-only scratch-harness measurements, with no independently available harness or managed-heap measurement. Source establishes unchanged shared graph/attachment/declaration owners. Mock responses prove protocol/policy behavior, not real-model judgment quality.

TASK-012 merge `ea18d0409512774cf6bde03d8577c15605d618c2` is outside this task candidate. User-reported checks still running on that merged tree are not passing evidence for this task and receive no implied integrated acceptance here.

Behavioral acceptance is **PASS** under the stated revision 2 exception. TDD compliance is **VIOLATED** as already recorded for most SDK/media/gateway/MCP journeys; the Vala reader's separate RED-first evidence remains valid. Later greens do not repair test-first history, and no historical RED or production churn is requested. Only this report was written; no source, authority, prior report, commit, merge or deployment was changed.
