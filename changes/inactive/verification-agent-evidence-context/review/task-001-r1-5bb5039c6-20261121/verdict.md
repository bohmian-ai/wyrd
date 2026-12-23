# TASK-001 R1 — FIX_REQUIRED

The original four findings are **closed**. The directed citation addition still has three implementation defects. FIND-TASK-001-5 is **DEFERRED, nonblocking** by the maintainer's subsequent instruction: “i reject a benchmark run. we will do that later.” Behavioral acceptance: **FAIL** for FIND-TASK-001-6 through -8. TDD compliance: **VIOLATED**, separately preserved.

## Subject and scope

Original base `958d367f31700be3a896d9f12a17770afe77a211`; prior candidate `005fe6dde788ddd8364d5f294b5cbba0ee59655a`; current candidate `5bb5039c6f36a50b5c0a0f1a33d0885094a3e02a`. Latest `git diff 005fe6dde 5bb5039c6`, with cumulative original range available. Prior candidate is an ancestor; no patch-correspondence adjustment is needed. Current immutable identities and uncommitted authority hashes are in [subject.md](subject.md).

Original approved specification: `SPEC-verification-agent-evidence-context` revision 6, TASK-001 REQ-011/012; prior [verdict](../task-001-005fe6dde-20261121/verdict.md) and R1 remediation remain context. The explicit R1.3 maintainer direction adds prompt-source citations, quote validation, correction turns and stricter required-citation handling; this is human scope expansion, not an original-review defect. Current citation/security architecture, root/nested rules, testing/execution guidance and applicable maintainer performance preference #24 govern acceptance. User exclusions for three verification-capacity and eight saved-login tests are honored.

## Independent assignments

- Fresh `r1_security`: prior security closure and affected credential/destination/failure paths; [report](task-review-domain.md).
- Fresh `r1_citations`: material citation behavior across loader, Skald, Vala, host, contracts and SDK/docs consumers; [report](task-review-citations.md).
- Fresh `r1_validator`: independent closure, coverage/proof, all proposals and final reconciliation; [validation](findings-validation.md).
- Fresh `r1_perf_validation`: focused independent validation of the validator-discovered performance evidence gap; [report](performance-validation.md).

Additional broad repo/maintainer/system/invariant reviewers are unnecessary: the specialists cover the material new boundaries, the validator retains other applicable rules, and there is no new durable schema, deployed recovery topology or shared coordination mechanism. Every selected report is present.

## Reconciled acceptance matrix

| Existing requirement / closure or directed behavior | Implementation and assertion/execution evidence | Result |
|---|---|---|
| REQ-011, original scenarios 1–2: runtime/startup and Card identity/version/projections | Ordinary declaration, boot/resolver/configuration remain unchanged by remediation; prior source-backed proof carries forward. Fresh exact Rust all-kinds declaration passes; current task records language parity and codegen checks. | PASS |
| REQ-012, scenario 3 / FIND-TASK-001-1 | Single metadata resolution feeds official SDK configuration/exchange. Changed-authority registered journey passes freshly and asserts no request to second token endpoint. | PASS; closed |
| REQ-012 secret diagnostics / FIND-TASK-001-2 | Static safe authorization errors; reflected-secret refusal journey passes freshly; traced output contains no credential/token markers. | PASS; closed |
| REQ-011/012, scenario 4: tenant/egress/redirect/cancellation | Unchanged prior boundary evidence remains valid; R1 protected journeys and reported full MCP suite exercise affected paths. | PASS |
| FIND-TASK-001-3: selected authoring gate | Fresh exact Rust authoring reproductions and Mcp declaration pass, retaining report quote/policy reference assertions. Python/TypeScript corresponding source assertions and recorded runs support their projections. | PASS; closed under directed addition |
| FIND-TASK-001-4: three panic contracts | Accurate `# Panics` sections at exact helpers. | PASS; closed |
| R1.3 prompt-source citations and stored quote | Per-call schema admits own prompt sources; reference resolution retains quote. Three-language sharing-policy assertions cover deliberate misquote, correction and stored canonical quote; fresh Rust run passes. | PASS for this ordinary path |
| R1.3 one complete safe correction within existing turns | Existing Vala assertion covers multiple rejection kinds; fresh Skald repair/exhaustion tests pass. Message construction omits later rejected positions. | FAIL — FIND-TASK-001-6 |
| R1.3 exact-once quote on supported evidence | Shared final/review classifier and bounded quote validation exist; loader/host inline-JSON assertions cover ordinary cases. Overlaps are undercounted and ordinary text files duplicate their units. | FAIL — FIND-TASK-001-7, FIND-TASK-001-8 |
| R1.3 required citations / optional behavior | Engine rejects zero accepted or any rejected for required direct Verdicts; optional judgments and native transforms retain their paths. Existing Rust/Python/TS assertions and supplied runs establish this policy. Counting defects above can feed it wrong results. | PASS for policy; defects above remain |

Benchmark qualification (FIND-TASK-001-5) is deferred to later work by explicit maintainer direction after review. It is outside this task's completion gate and R2 remediation. Performance remains unmeasured; deferral is not a passing benchmark result. The current instruction overrides preference #24's benchmark gate for this task.

Details and stable retained findings are recorded once in [findings-validation.md](findings-validation.md). Implement [TASK-001-R2-citation-validation-and-performance-proof.md](TASK-001-R2-citation-validation-and-performance-proof.md) before requesting remediation review. No contract ambiguity or new public requirement is introduced.

## Evidence limits, process and convergence

Fresh checks: three exact Rust authoring/declaration tests and two exact Skald tests PASS in validator runs; two exact security journeys PASS in specialist runs with tracing. Broader language journeys, owner tests, lint/type/codegen/docs/dependency checks are supplied R1 evidence, not rerun wholesale. The handoff accurately distinguishes the final building-block rerun from earlier 120/122 SDK groups. Unchanged acceptance rows retain prior source-backed evidence; excluded capacity/identity failures are not reopened. New citation defects are source-confirmed, without new dynamic reproductions; performance impact remains unmeasured.

TDD **VIOLATED** remains for original authorization redirects and the disclosed quote/schema/matching/host-validation/requiredness work; the correction turn was recorded test-first. Behavioral fixes do not repair process history.

This is the first remediation review: all original defects are closed, while newly authorized citation work introduced the three current defects. This is not two failed attempts at the same correction. Scope convergence is the bounded R2 citation correction and functional proof, without the deferred benchmark, unrelated debt or external MCP redesign.

Candidate and authority inputs remained unchanged. Review wrote reports/remediation only; no implementation, commit, merge, push, deployment or new review was launched.
