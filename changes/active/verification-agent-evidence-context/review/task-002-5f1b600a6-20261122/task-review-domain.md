# TASK-002 domain review

Domain review complete; **one proposed blocking defect awaits independent validation**. Base `12c424aeb439ed209a5df845d7bf772ad8410486`; fixed candidate `5f1b600a656332403d2a8639998e25a6105d8c71`. The initial BLOCKED status is withdrawn: the coordinator established that HEAD `97925bd368ed87445c2427f4a61b1f873b736033` only committed the already supplied spec/task documents with unchanged SHA256 fingerprints. `git diff 5f1b600a6 97925bd36 -- crates sdks fixtures docs` is empty, independently checked here. The reviewed production source and supplied authority did not change. This is a specialist report, not the consolidated acceptance verdict. DOMAIN-001 remains **UNVALIDATED** until the fresh validator checks it.

Scope inspected: approved working-tree spec revision 8 REQ-010/013; exact external tool identity, accepted authority, tenant-local registration and credentials, per-call authorization/audit/source revocation, retained provenance and delivered-output digest. Read governing security authorization/outbound sections, Mcp and verification-record architecture, original task/evidence, shared audit owner, hosted binding/dispatch, external connection owner, Card lookup/deletion/declaration lifecycle, workspace binding/confinement, and corresponding journey assertions. CodeGraph was consulted before source searches. Review resumed narrowly after the source-guard correction; no implementation files were modified.

## Security Audit

### Critical

No Critical finding.

### High

- **DOMAIN-001 — INCORRECT — UNVALIDATED:** `crates/wyrd/wyrd-server/src/mcp/external.rs:395` resolves a bound reference by kind/name/version without checking its pinned UID. Supported trigger: an attempt binds `mlflow@1.0.0`, UID A, and has an exact `tool:invoke` grant for A/search_runs; between calls a principal with registry deletion/declaration rights deletes A and declares the same tuple at a different permitted endpoint, receiving UID B. `Invocation::remote` authorizes/audits A (`verification/hosted/tools.rs:494`) and passes the pinned CardRef, but `registration` returns B's UID/spec (`external.rs:404`), and `connection` keys/connects by B (`external.rs:357`). The arguments can reach the replacement endpoint while call records retain A. This bypasses exact-UID invocation isolation and defeats revocation/provenance for the existing attempt. REQ-010 requires the exact selected Card throughout the attempt, exact UID/tool permission, and refusal after source revocation; REQ-013 requires exact retained provenance. Smallest correction: enforce equality with the bound UID at the existing registration owner before connection reuse/creation or argument transmission, preserving tenant checks and ordinary unbound registration behavior. Extend the existing two-call journey with delete-and-redeclare of the same tuple: old attempt refuses without a replacement-endpoint tool request or delivered source content, retaining A in its refused-call record; a later binding resolves B and cannot reuse A's exact grant.

  Lifecycle support is source-backed, not an invented mutation: `wyrd-sql/src/queries/cards/delete.rs:141` soft-deletes; `get.rs:20` excludes deleted rows from identity lookup; `wyrd-server/src/components/cards/service.rs:2099` uses that lookup for exact-version declaration, and `service.rs:1656` mints a new UID when absent. Migration `20261024000000_flat_card_identity.sql:16` makes tuple uniqueness exclude deleted rows. The existing pinning journey at `wyrd-mcp/tests/bifrost/mcp/verification.rs:3200` already deletes a bound Mcp Card between calls, but never redeclares its tuple. No runtime reproduction was performed. The affected read is unchanged from the base, but external Agent dispatch introduced in this task now relies on it to preserve the approved exact-UID permission boundary: this is a task seam defect, not an unrelated request to harden the old API.

### Medium

No additional Medium finding.

### Low / Defense In Depth

No optional hardening proposed.

### Positive Controls

- Hosted external dispatch checks the exact typed tool permission on the retained Caller and stages the ordinary audit before sending arguments (`verification/hosted/tools.rs:494`); the shared audit owner stages allowed and denied decisions without awaiting durable audit IO (`audit/mod.rs:121`). Binding does not refresh accepted grants.
- External resolution and registration read through `TenantConn`; cached connections are keyed by tenant and registered UID. Every tool call rereads the registration before cache use. Deletion without replacement is covered by the existing two-call journey.
- The outbound owner accepts tenant, CardRef and tool request, not Caller credentials; it constructs its own screened HTTP client and obtains integration credentials from the tenant-bound secure owner. Existing protected-server assertions inspect Authorization values, resource audience, secret-redacted failures and foreign-tenant denial (`wyrd-mcp/tests/bifrost/mcp/external.rs:822`). These are inspected assertions, not review-executed journeys.
- Shared dispatch retains typed identity/CardRef, arguments and recipient, hashes bounded delivered value plus media, and records zero delivered bytes/no digest on failure (`vala-verify/src/blocks/tools.rs:941`, `:970`, `:1086`). The media assertion at `tests/integration/blocks_agent.rs:625` checks exact digest and byte length.
- Model calls spend the existing invocation allowance before dispatch; argument and result byte caps and concurrency admission remain shared by built-in and external tools (`vala-verify/src/blocks/tools.rs:923`, `:968`, `:1302`). Source selection does not allocate a second accounting pipeline.
- `HostedTools::open` constructs an Invocation holding its accepted Caller and that attempt's workspace; filesystem and publish dispatch use this retained object, not a model-supplied execution selector. Workspace staging rejects archive links/special files and non-normal path components; the existing SDK permission/revocation journey checks narrowed and delegated principals (`sdks/wyrd-sdk-rust/tests/integration/hosted_agent_tools.rs:1385`).

## Assigned-boundary coverage

| Boundary | Evidence and assessment |
|---|---|
| Exact external UID/name grants; broad All; selection grants no authority | `PermissionScope::covers` compares typed identities; C7 exact/other UID/other tool/built-in/All assertions were rerun by coordinator and passed. Hosted C6 assertions distinguish no grant, other tool, exact grant, All and next-version denial. Covered, subject to DOMAIN-001 at lifecycle seam. |
| Accepted authority and per-call audit | ExecutionBinding retains Caller; HostedTools copies it into Invocation; every actual remote/built-in dispatch reaches the shared permission/audit owner. C6 reads two allowed/two denied exact-UID audit rows. No live-grant refresh or new audit pipeline found. |
| Source revocation and retained provenance | C6 deletes a bound source between calls and asserts no second upstream call, zero returned bytes and old identity on refusal. Same-tuple replacement defeats that outcome: DOMAIN-001. |
| Tenant isolation and outbound credentials | Resolve/registration/secure-identity reads use tenant connections; cache keys include tenant. Existing external-owner journeys assert two-tenant routing and integration token audience/absence of Wyrd credential. Hosted dispatch supplies the accepted tenant and does not supply caller headers to that owner. |
| Invocation workspace, fs/code/publish restrictions | Retained invocation owns workspace and producer/execution. Built-in dispatch rechecks its permission, and underlying owners still enforce domain permissions. Existing source-selected fixtures and C9 recorded seven journey passes; inspected narrowed/delegated/revocation assertions. No new workspace authority bypass found. |
| Delivered-output identity/digest/error semantics | Existing shared recorder remains the owner; media contributes to cap, SHA-256 and byte length; refused/cancelled/oversized delivery retains no source bytes/digest. C8 exact digest/count assertions inspected; actual source/result identity can become false through DOMAIN-001. |

## Evidence limits

No Cargo command was run by this reviewer. Original task C6 records two external hosted journeys passing; their assertions were inspected, but execution was not independently repeated here. Coordinator `verification.md` records candidate C7 scope/source contracts (two passed) and C5 media tests (two passed). Neither exercises DOMAIN-001. The original task discloses TDD violations; this security review neither repairs nor erases them. Credential-forwarding absence on the hosted path has structural support and predecessor owner assertions, but no dedicated hosted outbound-header assertion was found. That is a recorded proof limit, not a finding that credentials are forwarded. Independent validation of DOMAIN-001 and the primary reviewer's complete requirement/evidence matrix remain the coordinator's next steps.
