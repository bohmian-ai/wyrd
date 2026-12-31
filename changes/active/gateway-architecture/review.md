# Gateway architecture review

## Task readiness · READY

Claude Code Opus 5.6 at medium effort applied wyrd-task-review to approved
spec revision 2 and TASK-001 through TASK-004 on base `29e110da29`.
SHA-256 of the four proposed task files concatenated in ID order is
`fe2770df43245dff47fc54786952fea25ecad5232fc28a080ea1219791f8cccb`.

The revised plan closes the initial findings on destination use after
snapshot replacement, rotation without rebuilding, non-Chat coverage at
cutover and separation of final verification from slice acceptance.
A fresh review after the planning policy update found no blocking gaps.
Reuse source inspection for prepared deployment reuse alongside the Vault
rotation journey. Limit cost comparisons to changed paths and reconcile
once on the combined revision. No open readiness findings.

The reviewer assessed the supplied text only. Planning checked owners,
fixtures and runner selection separately. Implementation, candidate review,
CI and integrated acceptance remain outstanding.

## TASK-001 · PASS

Codex Astra 6.3 at medium effort applied `wyrd-task-review` to pinned candidate
`2063ce15ca..646398af73` (repair delta `f36abd5e7b..646398af73`) on branch
`wyrd/gateway-architecture/TASK-001`.

All five Round 1 blocking findings are closed with zero remaining blockers:
scripted observation and action selection share one lock with `entered`
signalling only `Step::Park`; pending cancellation and one-frame disconnect
observe upstream termination, assert `cancelled`, retain replay detection
through drain, and prove subsequent admission under a one-call concurrency
limit; SDK attribution, deadline dispatch observation, active-budget denial,
exact fallback audit count, and post-drain throttle failover headers/order are
verified; production rustdoc (`GatewayBootError::Transport` link and inherited
Tokio runtime `# Panics`) and the pinned execution record are complete.
Production direct dispatch, release feature exclusion of `test-support`,
handler future-size bound, hot-path invariants, and the 2,500-line file
ratchet (`pg_invocation_tests.rs` at 7,629 <= 7,641) passed. Advisory note on
`resilience.rs:740` framing detection left non-blocking.

## TASK-002 · PASS

Codex Astra 6.3 at medium effort applied `wyrd-task-review` to pinned candidate
`cd3919dcba..f35cf39d7a` (repair delta `e527164c5b..f35cf39d7a`) on branch
`wyrd/gateway-architecture/TASK-002`.

Both Round 1 blocking findings and the Responses fixture advisory are closed
with zero remaining blockers: exact cumulative delivery counts (1 and 2) in
`adapter/tests.rs` (4,967 lines, matching base cap), accurate buffered Vertex
variation guidance in `adapter/mod.rs` and `TASK-002-protocols.md`,
`Wire::OpenAiResponses` in stream fixtures, and incremental verification
pinned to `c38cbd78e9` with valid journey reuse from `a4a486e918`. Protocol
separation, relay isolation, Gemini/Vertex shared conversion, Decisions
isolation, overflow safety, and hot-path invariants passed.

## TASK-003 · PASS

Codex Astra 6.3 at medium effort applied `wyrd-task-review` to pinned candidate
`ef13a67573..ec70a70581` (repair delta `810cb147c5..ec70a70581`) on branch
`wyrd/gateway-architecture/TASK-003`.

All three Round 1 blocking findings are closed with zero remaining blockers:
distinct `held` and `next` request markers correlate each call's destination
and price (`0.0006` vs `0.0012`) so swapped destinations fail; prepared and
Vault fixtures enforce single expected credential headers and scan all
delivered header values for forbidden credentials; production rustdoc in
`adapter/http.rs` and `snapshot.rs` accurately states engine credential
ownership, resolution-before-screening, Skald header validation, and snapshot
deserialization failure boundaries; and the execution record qualifies
authentication-specific costs and secret lifetimes with incremental checks
pinned to `a3f410c77a` and valid reuse from `bcd093146a`. Production
prepared-deployment ownership, warm SQL capture, hot-path invariants, and the
2,500-line file ratchet passed. Pre-existing unrelated `wyrd-server-gateway`
rustdoc links (P7) remain disclosed outside this slice.

## Revision 3 readiness · TASK-005 through TASK-007 · READY

Claude Code Opus 5.6 at medium effort applied wyrd-task-review to the
proposed tasks together on base `f8cbd72295`. No blocking findings.
The caller verified the working files before and after review.

- Approved revision 3 spec SHA-256
  `90cbd0ff8b870fe80c6d633dde66bbd47cc1714865fe1dfc32d24b0310c2df34`
- TASK-005 through TASK-007 concatenated in ID order SHA-256
  `aa3dd647340693ed2ed3eef2a44325784222ab722b3b6812a14486cb8cc2a362`

TASK-005 delivers real provider selection before TASK-006 moves conversion.
The split isolates credential and destination risk. TASK-007 can proceed
independently. Coordinate packet edits and any shared invocation tests.
Check consumers again if the public pricing signature changes.

For TASK-007 compare the assembled routes from both `gateway_router` and
`gateway_ingress_router`. The latter registers inference in ingress.rs.
The caller confirmed existing models assertions in pg_invocation_tests.rs
cover a listed caller and an outsider. Check differing permitted subsets
as specified in TASK-007.

The reviewer inspected selected owners and assertions, relying on packet
evidence for SDK, resilience and Vault journeys. No implementation, tests,
discovery, file counts or OpenAPI comparison were performed in this review.
Readiness leaves delivery, CI and integrated acceptance outstanding.

## TASK-005 · PASS

Codex Astra 6.3 at medium effort applied `wyrd-task-review` to pinned candidate
`2ece94341d..59b4e9743d` (repair delta `396721493a..59b4e9743d`) on branch
`wyrd/gateway-architecture/TASK-005`.

Both Round 1 blocking findings and the deduplication citation advisory are
closed with zero remaining blockers: independent inspection of the compiled
`wyrd-server --release` binary matched its recorded SHA-256, confirmed absence
of `ProviderDispatch`/`Scripted`/`async_trait`, zero dispatch poll/drop
relocation targets (against 165,685 positive controls), and direct dispatch
calls on both compiled attempt paths; grouped rustdoc repairs (`Client::send`,
`GatewayEngine::walk`, `Vertex::client`) accurately state Tokio runtime,
cancellation/billing, and Rustls ownership preconditions; and the deduplication
citation matches `routing.rs`. Provider extraction across all six bindings in
`wyrd-gateway/src/providers/`, static dispatch, routing/HTTP/retry/Vault/prepared
behavior, hot-path invariants, and line ratchet (`adapter/tests.rs` at 4,963
<= 4,966) passed.

## TASK-007 · PASS

Codex Astra 6.3 at medium effort applied `wyrd-task-review` to pinned candidate
`1912fb7e62..c5f527cac4` (repair delta `5d1643b0a9..c5f527cac4`) on branch
`wyrd/gateway-architecture/TASK-007`, cleanly rebased onto `origin/main`
(`ab5d68a05c`) with zero conflicts and verified compiling against `TASK-005`.

Both Round 1 blocking findings are closed with zero remaining blockers: the
execution record accurately documents the unchanged 70/40 PostgreSQL partition,
eight-test `pg-servers` concurrency cap, and unfiltered gateway family
execution without overstating fast-run exclusion; and all 20 moved public
handlers and helpers in `routes/{inference,media,batches}.rs` document
`# Cancellation` and `# Panics` obligations with all 15 `utoipa` descriptions
pinned to preserve byte-identical OpenAPI (`gateway_router`,
`gateway_ingress_router`, and served `/openapi.json`). All 22 resulting Rust
files fit within 1,387 physical lines (<= 2,500 cap), workspace lint
inheritance and 110 -> 110 discovery parity hold, and executable logic is
unchanged. Pre-existing unrelated `wyrd-server-gateway` rustdoc links (V10)
remain disclosed outside this slice.

## TASK-006 · PASS

Codex Astra 6.3 at medium effort applied `wyrd-task-review` to pinned candidate
`ab0eaf6386..924d3e82b4` (repair delta `5834908970..924d3e82b4`) on branch
`wyrd/gateway-architecture/TASK-006`, cleanly rebased onto `origin/main`
(`251a114783`) with zero conflicts and verified compiling against `TASK-007`.

Both Round 1 blocking findings and the cost-table advisory are closed with zero
remaining blockers: `Scripted` replaces indirect `repeated: fn() -> Step` with
an exhaustive `Repeated` enum leaving zero function pointers across `wyrd-gateway`
while preserving return, park, release, and hang semantics across all seven
callers; grouped production rustdoc fixes (`BatchInput::fmt` `# Errors`,
`Client::stream` per-event limit, `stream`/`speak`/`lifecycle` `# Panics` and
`# Cancellation`, and `Target`/`check` Jev ownership qualification) and the
translated-event cost-table qualification are complete. Protocol extraction
under `wyrd-gateway/src/protocols/`, removal of former adapter implementations,
`adapter/tests.rs` split (4,963 -> 1,903; max 1,903 <= 2,500 across 41 files),
93 -> 94 discovery parity with the new falsifiable Google refusal test, stock
SDK journeys, and hot-path invariants passed.
