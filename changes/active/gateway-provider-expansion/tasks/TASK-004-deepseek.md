---
id: TASK-004
kind: implementation
status: proposed
spec: SPEC-gateway-provider-expansion
spec_revision: 1
requirements: [REQ-002, REQ-004, REQ-005, REQ-009, REQ-010]
depends_on: [TASK-003]
---

# Configure and invoke DeepSeek without taking over custom keys

[Phase 3](../design/notes.md#delivery-plan) · [Spec](../spec.md) · [Shared delivery rules](TASK-001-streamed-tools.md#shared-delivery-rules)

TASK-003 provides read compatibility. Enable the first new identity
with its administration, routing, reference pricing and real consumer.
Extend wyrd-spec gateway credential and deployment owners, existing admin
and snapshot paths, wyrd-cli gateway deployment put, providers/ and the
OpenAI wire owner. Reuse Skald transport and pricing.rs. Coordinate adapter
enums, SDK projections, schemas and CLI setup with subsequent bindings.
Exclude managed provisioning, Prompt expansion and new storage.

## Acceptance

1. Through the installed CLI supply deployment, adapter, exact models,
   credential name and local environment variable name. Inspect redacted
   readback and atomic composite apply. Missing key or invalid deployment
   leaves prior state unchanged. No key in argv, address input, price
   import or implicit grant. Preserve file-based setup and existing SDK,
   CLI, HTTP and MCP administration journeys on affected surfaces.
2. Bind builtin:deepseek beside a custom deepseek credential. Reject crossed
   identities, alternative auth, URL overrides and arbitrary colon IDs.
   Check unchanged grants, prices, payer and pins on the custom target.
   Reload and rotate the key. Verify the intended destination receives
   only the new credential. After revocation verify no dispatch. A second
   tenant must never reach the first tenant's credentials.

3. Discover deepseek-flash and complete Chat and stateless Responses with
   returned functions via stock OpenAI. Assert the exact two REQ-005 paths.
   Omit upstream store for absent or false. Refuse true, stored continuation
   and unsupported operations before dispatch. Distinguish failed terminal
   events from success and verify cached versus ordinary usage.
4. Apply the [common binding proof](#binding-proof) to both DeepSeek
   routes. For shared accounting, refresh the catalog and observe changed
   analytics with unchanged pinned enforcement. Check rejecting versus
   report-only unknown prices and missing, contradictory, malformed and
   overflowing counts. Count included cache and reasoning subsets once.
   Reuse these owner checks for TASK-005 and TASK-006.
5. Prove the writer transition below with the TASK-003 tenant scenario.
   Preserve its results for unchanged common paths in phase 4.

## Binding proof

For each adapter use installed CLI setup and verify typed administration
and redacted readback. Reject mismatched bindings in both directions,
alternate auth, URL overrides, unsupported operations and initial Agent
Prompt selection. Inspect the
production HTTPS destination at the binding because loopback masks host
errors. For each route use the real client and receiver to observe bounded
buffered and streamed text, path, stripped prefix, supplier-only bearer,
native errors and terminal usage. Check discovery, correct supplier price,
tenant override precedence and successful zero-credit BYOK with no debit.

For each writer, verify its stored values on the pinned reader in isolation.
Allow only delivered suppliers. Exercise the non-overlap upgrade with zero
old readers and no traffic before starting writers. Verify all candidates
can read new data before traffic resumes. Stop selection, drain attempts
and remove new configuration before rollback. No production activation.

## Verification

Use dev:test on wyrd-spec and wyrd-gateway routing, pricing and protocol
checks, server PG snapshots and the Python OpenAI lane. Run the
TASK-003 cutover lane with the first enabled writer.
Use affected gateway administration and inference journeys, including
gateway_server_journey, installed CLI setup (test:local-dev:journey for
changed local setup), SDK and MCP cases selected from test:gateway:journey.
Check generated surfaces. Reuse unrelated auth and retry proof.

Apply shared file and Clippy caps, open baseline and evidence rules.
