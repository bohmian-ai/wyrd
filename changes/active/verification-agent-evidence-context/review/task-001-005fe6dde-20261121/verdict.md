# TASK-001 — FIX_REQUIRED

Behavioral verification: **FAIL** acceptance, despite the four external-MCP scenarios' existing assertions passing. TDD compliance: **VIOLATED** for authorization redirect handling implemented before its Tier-2 test. Behavioral fixes cannot erase that history.

## Immutable subject and authority

Base `958d367f31700be3a896d9f12a17770afe77a211` → candidate `005fe6dde788ddd8364d5f294b5cbba0ee59655a`, reviewed with `git diff 958d367f3...005fe6dde`. Approved `SPEC-verification-agent-evidence-context` revision 6, original `TASK-001-external-mcp-registration.md`, assigned REQ-011/012. Repository and current uncommitted authority hashes are recorded in [subject.md](subject.md); those supplied files were left intact. No prior remediation round or convergence assessment applies.

Governing references: root AGENTS; `changes/spec-driven-development.md` and `changes/implementation-execution.md`; `agent_docs/{rust,errors,agent-surfaces,maintainer-style}.md`; `TESTING.md`; `architecture/wyrd-design.md` Mcp; `architecture/wyrd-security-posture.md` outbound credentials/SSRF and tenant isolation; SQL directory rules for unchanged tenant capability dependencies.

## Independent coverage

- `behavior-rev`: requirements, scenarios, source/callers, projections, documentation, repository rules, assertion strength, executable evidence and completion checks; [report](task-review-behavior.md).
- `domain-rev`: credential/token authorization, secure storage and tenant boundaries, destinations/DNS pinning, redirects, cancellation/bounds and SDK protocol fallback; [report](task-review-domain.md).
- Fresh `ponytail-rev`: independently checked requirements, proof, both reports and every retained proposal against source; [validation](findings-validation.md).

No additional invariant/system/repo/maintainer specialist was selected: this is one server connection owner with ordinary registry and secure-credential reuse, no new durable schema or broad tier rewrite, no new shared coordination protocol, and no recovery topology change. The primary retains unassigned repository/maintainability coverage; the domain specialist covers the material security boundary. All required reports are present.

## Reconciled matrix

| Requirement / original scenario | Implementation and assertions / execution | Result |
|---|---|---|
| REQ-011 / 1: runtime registration and real remote discovery/call | `ExternalMcp::{registration,connection,tools,call}`; `a_runtime_registration_reaches_the_remote_server` declares through public Cards SDK, checks identity, remote schema/arguments/result/counter. Four-journey independent run passed. Official SDK owns pagination and typed forwarding. | PASS |
| REQ-011 / 2: startup/runtime identity, content/version rules and projections | `register_mcp_cards` reuses ordinary declaration; `a_startup_registration_is_the_card_a_runtime_declaration_makes` checks startup read, no-op, stable conflict, new version and HTTP/MCP parity. Config/CLI tests and codegen rerun passed; existing Rust/Python/TS Mcp declaration successes are recorded. Separate selected authoring gate remains red. | PASS for Mcp behavior; completion failure below |
| REQ-012 / 3: supported standard authorization, resource, secret handling and refusal/recovery | `authorization`, `client_identity`, official rmcp auth client; protected registered journey independently passed resource/token isolation, revocation/refusal/reacquisition and tenant denial assertions. Adversarial discovery authority and diagnostic-text paths violate existing boundaries. | FAIL — FIND-TASK-001-1, FIND-TASK-001-2 |
| REQ-011/012 / 4: tenant/destination policy, redirects and cancellation | Tenant-scoped SQL/cache; registered tenant/counter/redirect/cancellation journey passed; four policy tests passed production scheme/address/name restrictions, exact operator allowlist and authorization redirect screening. Security source confirms screened/pinned connections. Accepted plain-JSON byte limit exception retained. | PASS for this boundary; scenario 3 credential defects remain |
| Applicable completion invariants | Selected Rust authoring journey independently reproduced red; three new expect-bearing helper docs omit mandatory panic sections. | FAIL — FIND-TASK-001-3, FIND-TASK-001-4 |

The four retained findings, their concrete triggers, source proof and minimum corrections are recorded once in [findings-validation.md](findings-validation.md). No contract ambiguity or new product requirement is introduced. Apply [TASK-001-R1-external-mcp-boundaries.md](TASK-001-R1-external-mcp-boundaries.md) before seeking remediation review.

## Verification and limits

Fresh primary runs: four Postgres external journeys PASS; four external policy tests PASS; exact configuration test PASS; exact CLI fixture test PASS; `mise run codegen:check` PASS with generated outputs unchanged. The exact Rust `authoring::local_artifacts_reuse_and_keep_versions` journey FAILS with the recorded Citation schema error. Commands/run identities are in the behavior report.

Format, Clippy, dependency, tenant-isolation and workspace-hack checks, language Mcp declaration journeys and prior RED/GREEN results are supplied implementation evidence, not additional validator reruns. The other two reported authoring failures were not independently rerun. No whole-change aggregate, live third-party integration, cross-platform qualification or future Agent binding was performed. Security counterexamples were source-validated against locked dependency code; exploit executions are not claimed. The candidate and authority hashes remained unchanged through validation.

Review made reports only; it did not implement remediation, commit, push, merge or deploy.
