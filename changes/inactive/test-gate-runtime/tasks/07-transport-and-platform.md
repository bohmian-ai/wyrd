---
id: TASK-007
kind: implementation
status: superseded
spec: SPEC-test-gate-runtime
spec_revision: 2
requirements: [REQ-04, REQ-06]
depends_on: [TASK-006]
---

# Reuse routed responses and platform state within one journey

Start from TASK-006's surviving HTTP and gRPC assertions. Use the 11 [transport](../../../initiatives/test-gate-runtime/research/transport-journeys.md) and nine [platform](../../../initiatives/test-gate-runtime/research/platform-journeys.md) groups in `crates/wyrd/wyrd-testing/tests/{server_transport,server_platform}/`. Preserve original in-process, bound and browser boundaries. Each group owns shutdown and discards an invalid fixture. Keep distinct targets, cold starts and credentials. Resolve active filter references when a case moves.

## Acceptance

1. **Consumer inspects the served contract (REQ-06).** In `pg_openapi_contract.rs`, fetch through the composed router once via `served_document`, verify status and media type, close the server and pass the borrowed result to all 22 labeled checks. Keep the existing composed-surface entry. A broken operation, security mapping, schema or error must identify its failing check. Exercise live routes separately, including the three refusal inputs. Generated JSON alone cannot establish routing.
2. **Caller reaches a protected or public endpoint (REQ-06).** Apply the remaining transport rows to `pg_router_smoke.rs`, `pg_merge_http_protected.rs` and `pg_grpc_ingest_smoke.rs`. Reuse one state across protected and raw compositions, preserving missing and present request IDs, refusal codes, panic conversion and anonymous health. Keep the explicit target matrix, console origin settings, authenticated listener and peer discovery results. Assert timeouts and join results where required. A broken middleware layer or a stopped listener must fail.
3. **Administrator changes access (REQ-04, REQ-06).** Exercise the platform audit pairs through their real clients. Inspect one permission catalog for both assertion sets, retaining bearer and cookie paths, one and 50 binding captures, cold restart and warm follow-up. Preserve role boundaries, cross-principal refusals, credential rotation, revocation and persisted-session behavior. Check forbidden effects before later grants can hide them. Compare actual starts and declaration counts with the 53 → 17 and 20 → 10 start estimates. For each merged family demonstrate the labeled failure on a broken observable at its original boundary. Keep separate fixtures for incompatible state.

Use `mise run dev:journey -- server_transport 'all()'` and `mise run dev:journey -- server_platform 'all()'` for ordinary targets. Run `mise run test:identity:journey`, `mise run test:bifrost:integration:server` and affected browser suites for their environments. Retain configured-origin and ignored selections. Run `mise run fmt:check` and `mise run lints`.
