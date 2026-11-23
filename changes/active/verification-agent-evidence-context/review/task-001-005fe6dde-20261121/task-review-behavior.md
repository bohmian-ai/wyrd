# TASK-001 independent behavior review

## Subject and scope

- Base: `958d367f31700be3a896d9f12a17770afe77a211`.
- Candidate: `005fe6dde788ddd8364d5f294b5cbba0ee59655a`; HEAD remained at this identity during review.
- Approved contract: `SPEC-verification-agent-evidence-context`, revision 6; current working `spec.md`, SHA-256 `84da10fd7c1e15fa019a5607cf43635b5b3fef1f32d6cfef7c17146a386d1fc8`.
- Original task: `tasks/TASK-001-external-mcp-registration.md`, SHA-256 `ab9378062fb9bd1fedd0b2802799e1b0afcbba95b08c2f0a50871e23a4bf61b8`.
- Reviewed `git diff 958d367f3...005fe6dde`, current packet, AGENTS, workflow/execution/testing guidance, maintainer/Rust/error/agent-surface guidance, and the owning Mcp and outbound-security sections. Existing uncommitted packet/architecture work was treated as supplied governing context and left untouched.
- Primary scope: REQ-011/012 scenario coverage, source flow, executable assertions, projections, repository rules and evidence. The separate domain review owns detailed authorization, credentials, network policy and tenancy analysis; those conclusions are not assumed here.

## Navigation and implementation assessment

`config::McpConfig` describes startup files and deployment-only private origins. `boot::register_mcp_cards` loads exactly one Mcp Card, resolves the tenant and SYSTEM principal, and calls the ordinary declaration owner. Runtime SDK declarations use that same owner and ordinary version/content rules. `AppState.external_mcp` owns the tenant/Card-keyed connection cache; `ExternalMcp::registration` uses `ServerPostgres::tenant_conn` and the tenant-scoped Card query, and refuses an unavailable immutable blob. `connect` builds a screened official rmcp Streamable HTTP transport; `tools` uses rmcp's `list_all_tools`; `call` forwards the typed request and returns the typed result. An abandoned call emits the protocol cancellation notification; a failed exchange forgets its cache entry so the next use reconnects.

No new public discovery/call endpoint exists in this task: TASK-002 consumes the server owner. The registered-call journeys therefore use the public declaration SDK against the booted server/Postgres and invoke its registered owner. This is a credible seam for TASK-001, without claiming the later hosted-Agent journey already exists. The fixture defines its own schema and response; no tool definition is copied into production.

The base already contains the required `McpSpec` connection contract and Rust/Python/TypeScript authoring projections. Current source inspection found `transport/url/scopes`, rejection of removed `server_name/tool_refs`, and no remaining old-shape consumers in the searched docs/examples/fixtures/authoring projections. Generated contract parity was independently checked. Existing authoring test results for the Mcp shape are recorded in the task. A new documentation page is not an obligation inferred from the instruction to update consuming docs; no existing Mcp-Card page consuming the removed fields was found.

The owner reuses existing registry, credential and screened HTTP capabilities. Dependency additions enable official rmcp client/auth support at the server and a real remote protocol fixture in the existing MCP journey binary. There is no new migration, durable catalog, client credential schema, stdio launcher or SDK-owned durable behavior. Agent invocation/hot-path binding and its measurements belong to TASK-002; this task has no current verification/gateway caller to `external_mcp`, so a hosted-execution benchmark is not claimed here.

## Requirement/scenario matrix

| Existing requirement/scenario | Implementation and assertion evidence | Assessment |
| --- | --- | --- |
| REQ-011 / scenario 1: runtime registration, remote-owned discovery/schema/call | `external.rs` journey 406–452 declares the checked-in Card through `Cards`, checks exact identity, remote tool/schema, arguments, structured response and remote call counter. `ExternalMcp::{registration,connection,tools,call}` reaches the registered URL. Independent 4-journey run below passed. | PASS |
| REQ-011 / scenario 2: one startup/runtime contract, identity/content/version semantics and registry projections | `boot::register_mcp_cards`; journey 468–573 reads the startup Card via SDK, repeats identical declaration as `IdempotentNoop`, rejects spec drift with its stable code, declares a new version, checks two HTTP versions and MCP `cards.get` parity. Exact config and CLI tests passed independently. Existing SDK-shape journey evidence recorded in task; codegen parity passed independently. | PASS for Mcp behavior; mandatory red authoring gate remains below |
| REQ-012 / scenario 3: supported client-credentials flow and explicit failure/reacquisition | Journey 712–843 uses separate authorization/resource listeners, creates the identity through `OperatorConnections`, checks the token resource and presented token, absence of caller API key/secrets, revoked/refused issuance, recovery token and foreign-tenant denial. Independent run passed. Credential/destination correctness beyond these assertions is assigned to domain review. | PASS for executed assertions; domain acceptance pending |
| REQ-011/012 / scenario 4: tenant-bound registrations, no transport redirects, cancellation and network policy | Journey 588–694 checks tenant-specific remote counters, absent foreign registration, redirect target counter stays zero, cancelled remote work is released, and subsequent call succeeds. Four `mcp::external::tests` independently passed and exercise production screening, exact allowlist, name resolution, authorization redirects and redirect-hop refusal. | PASS for executed assertions; domain acceptance pending |
| Repository completion requirements | Required owner checks are recorded in the handoff; codegen independently passed. A named, affected authoring journey was independently reproduced red. Several newly introduced panic-capable helpers omit required panic rustdoc. | FAIL: BEH-001 and BEH-002 below |

Official SDK pagination and typed-result forwarding are structurally established by using `list_all_tools` and the SDK request/result types. The new fixture offers one page and structured content; it does not independently qualify every upstream protocol feature. Provider image conversion, journal continuation and per-invocation catalog retention are TASK-002/REQ-013 behavior, not proof supplied by this task.

## Independent execution

All commands used the immutable candidate source and ran sequentially. Cargo commands were coordinated with the orchestrator; no source was changed.

1. `mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(/mcp::external::tests::/)'`: **4/4 PASS**, run `f51128ab-cbbe-4f2f-868d-96267045b8bd`.
2. `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-mcp --test mcp -P journey --run-ignored=all -E 'test(/^external::pg_tests::/)'"`: repository migration PASS; **4/4 journeys PASS**, run `f73468f5-5430-42c8-beb6-c2e6b0be113b`.
3. `mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(=config::tests::mcp_section_parses_registrations_and_private_origins)'`: **1/1 PASS**, run `729e299c-8fbb-4df9-9093-42f3b30a004c`.
4. `mise exec -- cargo nextest run --locked -p wyrd-cli --lib -E 'test(=card::tests::check_accepts_the_checked_in_external_mcp_card)'`: **1/1 PASS**, run `471f910e-2e41-4592-ba8c-0c52fc633e9f`.
5. `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && WYRD_LOG=info,wyrd_server=debug RUST_LOG=info,wyrd_server=debug cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=authoring::local_artifacts_reuse_and_keep_versions)' --no-capture"`: both migration owners PASS; **0/1, FAIL**, run `60b82e43-ea25-4118-900d-0e81d7a69ff9`, exit 100. A second identical run captured the trace in `/tmp/task-001-authoring-review.log`; that scratch file is not a durable review artifact. Relevant observed trace is quoted under BEH-001.
6. `mise run codegen:check`: **PASS**, exit 0. Generated wire types and error/UI outputs remained unchanged; component/theme checks passed.

Format, Clippy, dependency, tenant-isolation and workspace-hack success are supplied implementation/handoff evidence, not independent reruns here. Python/TypeScript Mcp authoring successes and the other two reported Citation failures were not independently rerun. Broad aggregate suites, live external services, every supported operating system and future Agent binding were not run. These limits do not turn the reproduced red gate green.

## Proposed findings for independent validation

### BEH-001 — VIOLATION: affected authoring verification remains red

- Authority: AGENTS Testing (“Never circumvent a gate … A red gate is yours to fix whoever turned it red”); `changes/implementation-execution.md`, Focused verification (“A red lane blocks completion whoever turned it red”); task scenario 2's affected SDK authoring verification.
- Exact locations: `sdks/wyrd-sdk-rust/tests/integration/authoring.rs:78–81` (`judge_policy`), failing assertion at `:867`; task evidence at `tasks/TASK-001-external-mcp-registration.md:130–134` classifies the known failures as unrelated and leaves them unresolved.
- Starting conditions/trigger: run the already-selected Rust SDK authoring journey against repository Postgres and its scripted policy judge using the exact command above.
- Expected: the affected authoring journey passes while preserving the existing accepted citation contract and policy decisions.
- Actual: the test fails; the `sharing-policy-satisfied` requirement becomes `Inconclusive` with `WYRD_AGENT_422_STRUCTURED_INVALID` and `/$defs/Citation/additionalProperties, /$defs/Citation/required` (twice). The trace identifies the failing assertion at line 867.
- Evidence-backed cause: `judge_policy` constructs model-written `{slot, locator}` citations at lines 78–81. `Verdict::cite_by_reference` (`crates/wyrd-spec/src/verification/execution.rs:1670–1678`) makes the workspace Agent response Citation a closed object requiring only `reference`. The fixture's returned objects therefore have prohibited keys and lack the required key. This explains both reported schema keywords without blaming the Mcp transport.
- Consequence: a required affected verification lane cannot pass; the task cannot complete merely because new external-MCP tests pass. This is a completion/gate violation, not evidence that external MCP itself breaks policy verification.
- Smallest correction: diagnose and adapt the existing scripted judge fixture(s) to consume server-issued evidence references from their real tool output; preserve the production citation/schema validator and existing assertions. Trace the two other reported authoring failures to their shared owner rather than applying three independent symptom patches. The implementer must use the required fresh read-only diagnostician before changing an out-of-write-set test/fixture. Rerun the exact three reported failures and the previously selected Mcp declaration tests; no whole-change aggregate or historical RED is demanded.

### BEH-002 — VIOLATION: new panic-capable helpers lack mandatory panic rustdoc

- Authority: AGENTS Code requires rustdoc with `# Panics` when an item can panic and states that missing rustdoc blocks merge; `agent_docs/rust.md`, Rustdoc explicitly includes private/test helpers.
- Exact new items: `crates/wyrd/wyrd-server/src/mcp/external.rs:577` (`tests::production`), `:588` (`tests::allowed`) and `:624` (`tests::endpoint`).
- Starting conditions/trigger: a malformed allowlist or URL passed to the first two helpers, or listener bind/address failure in the HTTP fixture helper.
- Expected: each item's rustdoc states its actual panic precondition, so its fixture contract can be changed safely.
- Actual/evidence: `production` calls `HttpsOrigin::parse(...).expect("test origin parses")`; `allowed` calls `Url::parse(...).expect("test URL parses")`; `endpoint` expects bind/address results. Their rustdoc has only a brief description and no `# Panics` section.
- Consequence: the explicit per-item merge requirement is unmet. This finding is limited to concrete `expect` paths in newly added helpers; it does not infer an undocumented production panic from ordinary test assertions.
- Smallest correction: add concise, accurate panic sections at these new helpers; inspect the remaining changed helper docs for the same requirement while touching them. No behavior change, abstraction, added test or unrelated documentation rewrite is needed. Source inspection plus format/lint checks establishes closure.

## Process and limits

External-MCP behavioral assertions above passed independently; final behavioral acceptance still requires the separate domain report and validation. Recommended disposition from this primary scope is **FIX_REQUIRED** for the mandatory completion violations, subject to independent validation.

TDD compliance: **VIOLATED**, as disclosed. The authorization redirect adapter preceded its Tier-2 redirect test, so that piece has no historical RED. Later passing execution cannot repair history; no reversal of correct code or manufactured RED is requested. Other claimed RED/GREEN results are task-record evidence, not reconstructed history.

The approved task record explicitly preserves unbounded plain-JSON response bytes while retaining the request/SSE ceilings; this primary review does not replace that maintainer decision with a newly invented byte cap. Identity-selection and credential trust remain material domain-review subjects. No source, architecture, task, commit or generated contract was changed by this review.
