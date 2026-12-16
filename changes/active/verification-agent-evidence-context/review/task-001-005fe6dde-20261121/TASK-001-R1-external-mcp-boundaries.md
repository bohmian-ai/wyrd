---
id: TASK-001-R1
kind: remediation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 6
original_task: TASK-001-external-mcp-registration.md
findings: [FIND-TASK-001-1, FIND-TASK-001-2, FIND-TASK-001-3, FIND-TASK-001-4]
---

# Preserve external MCP credential boundaries and complete selected proof

Reviewed base `958d367f31700be3a896d9f12a17770afe77a211`, candidate `005fe6dde788ddd8364d5f294b5cbba0ee59655a`. Original task: `../../tasks/TASK-001-external-mcp-registration.md`. Authority, diagnosed paths and evidence: [validation](findings-validation.md), [verdict](verdict.md). Implement against these existing findings and revision 6 REQ-011/012; no new product behavior is authorized.

The user can register and call an external MCP server, but its discovery must not redirect a selected integration identity to another authority, and a rejected token request must not expose that identity through Wyrd diagnostics. Complete the already-selected authoring proof and mandatory new-helper documentation as part of task completion.

## Correction boundary

- **FIND-TASK-001-1:** keep the selected token authority and tenant identity bound through the actual `ExternalMcp` authorization exchange. Reuse official rmcp metadata/configuration/exchange facilities and the existing screened HTTP/credential owners. The current repeated discovery can change the token origin after the first identity was opened. Reject changed authority before delivery or ensure the exchange uses the metadata for which the identity was selected. No custom credential fields, SDK protocol fork or weaker network policy.
- **FIND-TASK-001-2:** map authorization failures to safe Wyrd error context at `ExternalMcp`; raw SDK/provider text currently carries standard OAuth `error_description` into the public error. Preserve explicit failure and stable error code, and never emit discarded secret-bearing text to logs.
- **FIND-TASK-001-3:** repair the selected authoring fixtures at their existing owner. Rust `judge_policy` emits old slot/locator citations while the current workspace schema requires server-issued references; this is independently traced and reproduced. Obtain the execution workflow's required fresh read-only diagnosis before changing out-of-write-set fixtures, trace the other two reported failures rather than assuming their cause, and reuse the common fixture correction where it fits. Preserve production citation validation and canonical-citation assertions.
- **FIND-TASK-001-4:** add accurate panic rustdoc to the three new `external.rs` test helpers `production`, `allowed`, and `endpoint`. Documentation only; no new behavior or test is needed for these sections.

Affected consumers are the reusable registered MCP connection and its startup/runtime registrations, protected-call journeys and SDK authoring fixtures. Preserve unauthenticated access, resource/audience-correct tokens, tenant isolation, operator private-origin policy, no transport redirects, validated authorization redirects, cancellation/session reuse, exact Card/version rules and unchanged SDK projections. Keep the accepted client-credentials selection and plain-JSON response limitation. Hosted Agent binding, other grant types, a new credential-binding schema, unrelated refactors and historical RED reconstruction are outside scope.

## Observable closure

1. **Authority remains bound** (FIND-TASK-001-1; REQ-012). Extend the existing protected registered-call journey with a controlled resource that changes advertised authorization/token authority between discovery passes. An existing identity for the first authority must never be received at the second authority; failure is explicit. The ordinary protected flow still succeeds with the resource-correct token. Use Tier 1 public declaration → `WyrdTestServer`/Postgres → existing connection owner → remote fixture, with focused Tier 2 adapter proof only where needed.
2. **Provider rejection cannot disclose secrets** (FIND-TASK-001-2; REQ-012). The authorized token endpoint returns a standard OAuth refusal whose description contains the submitted secret and a token marker. Registered use fails explicitly with the stable Wyrd error, and returned diagnostics contain neither marker. Capture relevant tracing to establish absence from diagnostics without printing real credentials. Reuse the existing protected fixture rather than adding an independent auth harness.
3. **Selected authoring proof passes** (FIND-TASK-001-3; mandatory completion rule). Run exact Rust `authoring::local_artifacts_reuse_and_keep_versions` and `authoring::multi_component_service_verifies_each_subject`, and Python `test_local_artifacts_and_declaration_parity` at `sdks/wyrd-sdk-python/tests/integration/cards/test_authoring_journey.py`. Their scripted judges consume the server-issued references from actual tool results; the existing expected policy/canonical citation assertions remain intact. Rerun the selected Rust/Python/TypeScript `definitions_register_all_kinds` checks for Mcp declaration. Use existing scoped SDK journey wrappers and repository-managed Postgres, not broad aggregates.
4. **Fixture panic contracts are documented** (FIND-TASK-001-4; AGENTS rustdoc rule). Source review confirms concise `# Panics` preconditions at each identified helper. No runtime assertion is needed for rustdoc text.

## Runners and affected checks

The existing focused external journey runner is:

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-mcp --test mcp -P journey --run-ignored=all -E 'test(/^external::pg_tests::/)'"
```

For new named scenarios, record and execute their exact selectors as well. Existing external policy coverage uses:

```sh
mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(/mcp::external::tests::/)'
```

The reproduced Rust failure command is recorded in `task-review-behavior.md`, using `db:migrate:all:inner`, package `wyrd-ai`, target `integration`, journey profile and exact `authoring::local_artifacts_reuse_and_keep_versions` selector. Use its equivalent exact selector for the other Rust failure. Python and TypeScript use the existing `py:test:integration` and `ts:test:integration` setup/build wrappers scoped to the named tests; confirm their actual command bodies in `mise.toml` before execution.

Run `mise run fmt`, `mise run lints`, affected dependency/tenant checks, and `mise run codegen:check`; run Python format/lint/type checks if Python fixtures change. Execute Cargo-backed work sequentially. Record actual assertions, focused commands/results and any limits in the original task's execution evidence. Preserve **TDD: VIOLATED** for the original redirect handling; use test-first execution for new behavioral corrections. Return implementation evidence to the maintainer without launching another review.
