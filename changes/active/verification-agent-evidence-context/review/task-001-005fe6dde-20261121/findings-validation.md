# TASK-001 independent validation

Disposition: **FIX_REQUIRED**. Reviewed the immutable identities and authority hashes in [subject.md](subject.md), approved revision 6 REQ-011/012, original task, actual cumulative diff, [behavior report](task-review-behavior.md), and [security report](task-review-domain.md). Independently traced each proposal against current source, locked rmcp 3.3.0 and oauth2 5.0.0 source, assertions and the reproduced authoring failure trace. No source or authority was changed. The reconciled acceptance matrix is in [verdict.md](verdict.md).

## Retained findings

### FIND-TASK-001-1 — INCORRECT: credential authority changes after identity selection

**DOM-001: CONFIRMED.** REQ-012 and `architecture/wyrd-security-posture.md`, Outbound credentials and SSRF defense, require credential delivery under the exact tenant/provider/origin/auth authority.

At `crates/wyrd/wyrd-server/src/mcp/external.rs:436–458`, Wyrd resolves authorization metadata, selects and opens the tenant's Http/Basic identity for the resulting token endpoint origin, then calls `OAuthState::authenticate_client_credentials` with that identity. Locked rmcp `src/transport/auth.rs:3945–3956` calls `resolve_metadata` again, replaces metadata, configures the OAuth client, and exchanges the already selected identity. `resolve_metadata:1516–1536` really repeats discovery; resource metadata controls the authorization-server candidates (`:2525–2611`). `configure_client_credentials:3005–3061` derives the destination from the new metadata. Wyrd's `ScreenedAuthorization::send` at `external.rs:133–140` screens network reachability but does not bind credential-bearing requests to the selected origin.

Starting with a tenant identity for a legitimate authorization server, a registered remote resource can advertise that server on the first resolution and an attacker-controlled public HTTPS authorization server on the second. Each server can have internally valid issuer metadata. Both destinations pass network screening. Expected: the legitimate identity never reaches the foreign origin. Actual: the SDK submits that identity to the second token endpoint. This exposes an existing client secret; it is distinct from the approved selection of an identity belonging to the advertised origin.

Smallest correction: bind resolved token authority and selected identity through the actual official-SDK exchange at `ExternalMcp`, using existing SDK metadata/configuration/exchange facilities or enforcing credential authority at delivery. Preserve tenant storage, destination screening, SDK protocol mechanics and the existing Card contract. A changed-authority registered-call fixture must prove the foreign token endpoint receives no secret and failure is explicit, while the ordinary protected journey still succeeds. This is a source-proven defect; no exploit execution is claimed.

### FIND-TASK-001-2 — VIOLATION: raw authorization errors expose provider secret echoes

**DOM-002: CONFIRMED.** REQ-012 and the outbound security authority prohibit client secrets/tokens in diagnostics. `agent_docs/errors.md`, Crate-local errors, also prohibits raw provider strings in public payloads.

At `external.rs:428–429,459–460`, authorization errors flow into `upstream` (`:563–566`) and are interpolated into `WyrdError::UpstreamFailure.message`. Locked rmcp `auth.rs:3125–3130` interpolates OAuth `RequestTokenError`; oauth2 `src/error.rs:90–107,119–120` renders a standard server error's `error_description` verbatim.

Starting with an identity sent to its authorized token endpoint, a standard rejection whose description echoes the submitted secret therefore returns that secret through Wyrd's error surface. Expected: explicit failure without secret-bearing remote text. Actual: remote error text survives the entire mapping. The existing fixture (`wyrd-mcp/tests/bifrost/mcp/external.rs:306–311`) returns only `invalid_client`; its secret-absence assertions at `:811–812` cannot establish this boundary.

Smallest correction: sanitize authorization failure mapping at `ExternalMcp`, retaining the stable error code and useful safe context without logging raw discarded provider data. Extend the registered protected-call fixture with an OAuth error description containing the submitted secret and token marker; require explicit failure and absence of both from returned diagnostics. No production protocol redesign is required. Source propagation is confirmed; this refusal variant was not dynamically run during review.

### FIND-TASK-001-3 — VIOLATION: selected authoring verification remains red

**BEH-001: CONFIRMED.** Root AGENTS Testing and `changes/implementation-execution.md`, Failure routing/Focused verification, explicitly prohibit declaring completion with a red selected lane regardless of provenance. Original task scenario 2 selected SDK authoring proof.

The independently reproduced exact Rust authoring journey fails at `sdks/wyrd-sdk-rust/tests/integration/authoring.rs:867`, with `sharing-policy-satisfied` becoming Inconclusive and `WYRD_AGENT_422_STRUCTURED_INVALID` naming `/$defs/Citation/additionalProperties` and `/$defs/Citation/required`. Execution command and run identity `60b82e43-ea25-4118-900d-0e81d7a69ff9` are recorded in the behavior report. I checked the trace and fixture: `judge_policy` at `authoring.rs:78–81` emits model-authored `slot/locator`, while `Verdict::cite_by_reference` at `crates/wyrd-spec/src/verification/execution.rs:1670–1678` requires a closed `reference` object. That mismatch explains both schema errors. This is a completion violation, not an external-MCP regression claim.

Expected: the already-selected authoring proof passes without weakening the production citation contract. Smallest correction: update scripted judge fixture behavior at its owner to consume server-issued evidence references from actual tool output; diagnose the two other reported authoring failures and reuse their common correction where applicable. Preserve canonical resolved-citation assertions. Run the three reported failures and the selected Mcp declaration checks through existing repository-managed runners. Review does not assume the two unrerun failures have an identical cause. The required out-of-write-set diagnostician must precede implementation as the execution workflow specifies.

### FIND-TASK-001-4 — VIOLATION: new fixture helper panic contracts are absent

**BEH-002: CONFIRMED.** Root AGENTS Code and `agent_docs/rust.md`, Rustdoc, explicitly require `# Panics` for possible panics, including private/test helpers.

New `tests::production` (`external.rs:577`) expects allowlist parsing; `tests::allowed` (`:588`) expects URL parsing; `tests::endpoint` (`:624`) expects listener bind/address operations. Their rustdoc has no panic section. Malformed helper input or unavailable fixture listener triggers these concrete paths. The explicit merge requirement is unmet even though executed tests pass.

Smallest correction: document these actual panic preconditions concisely at the three helpers. This does not require production churn, a new test, an abstraction, or unrelated documentation work. Source inspection and normal format/lint checks establish closure. Ordinary test assertions alone are not retained as an additional finding.

## Coverage and excluded proposals

Both selected discovery reports are present. Primary coverage plus a security/tenancy specialist is sufficient for this bounded server owner; no new persistent schema, broad cross-tier rewrite, independent shared-state lifecycle or deployed recovery topology warrants another specialist. Actual tenant query capabilities, producer/consumer seams and SDK dependencies were inspected rather than relying on boundary scanners alone.

The official `list_all_tools` delegation and typed SDK request/result forwarding establish the required protocol owner structurally, with the registered-call journeys proving its connection to the selected Card. The fixture is single-page; no claim is made to independent requalification of rmcp pagination or every supported result variant. There is no Wyrd cursor transformation to audit. No additional evidence-gap finding is retained for unmodified SDK internals.

No new documentation page is required merely because no prior Mcp Card page exists; no stale removed-field documentation consumer was identified. `legacy_version: None` does not disable rmcp Auto legacy fallback (`service/client.rs:785–831`); no protocol-version finding is retained. Plain JSON byte-unbounded responses and the client-credentials selection rule are recorded maintainer decisions, not review-invented defects. Findings 1 and 2 enforce existing secret boundaries within those choices. TASK-002 owns Agent binding, per-invocation retention, provider images and hosted-execution measurement; the candidate adds no current verification/gateway/Bifrost execution caller requiring a hot-path benchmark.

Primary reruns establish four external journeys, four external policy tests, configuration and CLI checks, and codegen parity. Broader supplied checks and language-projection results remain recorded implementation evidence. Security counterexamples are source-proven, not freshly executed exploits. TDD remains **VIOLATED** for the redirect adapter written before its test; no historical RED repair or reversal of working behavior is requested.
