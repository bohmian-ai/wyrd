---
id: TASK-003
kind: implementation
status: complete
spec: SPEC-gateway-provider-expansion
spec_revision: 1
requirements: [REQ-004, REQ-005, REQ-009, REQ-010]
depends_on: [TASK-002]
---

# Keep tenant snapshots usable across the provider rollout

[Phase 3](../design/notes.md#identity-cost-and-rollout) · [Spec](../spec.md) · [Shared delivery rules](TASK-001-streamed-tools.md#shared-delivery-rules)

An old reader can fail the whole tenant because service.rs decodes all
deployments together. Ship a compatible reader before the first writer.
This protects unrelated calls through snapshot invalidation. TASK-002
supplies the projection which must not advertise inactive combinations.

Extend the existing wyrd-spec gateway contracts, administrative readers
and prepared provider bindings for the four REQ-004 identities. Keep
server writes closed for new values in this revision, even through direct
API calls. No new flag, migration, compatible alias or enabled operation.

## Acceptance

1. Load a tenant snapshot containing existing custom bindings and each
   new REQ-005 adapter and credential pair through the real storage decode
   boundary. Exercise invalidation and reload. Confirm redacted readback,
   continued operation of an existing allowed model and unchanged price
   and payer. No supplier traffic or advertised support for inactive routes.
2. Keep nonreserved custom IDs valid. Accept only the four additional
   builtin: identities in gateway decoding. Reject mismatched identities,
   unknown variants and new-value writes including direct credential,
   deployment and composite apply through the public server. Verify no
   partial state. Existing administration remains operational.
3. Pin this reader-only build by commit. Demonstrate the supported cold
   cutover in an isolated local lifecycle. Drain and stop every old
   replica, verify zero old readers and no traffic, start the candidate
   everywhere, then verify ordinary admin writes and continued refusal of
   all four new identities before restoring traffic. Document downtime
   and the direct upgrade path in operator guidance even if the reader
   and writer ship in one release.

## Handoff boundary

Retain the pinned reader for TASK-004 through TASK-006. Those writers own
compatibility and rollback proof for their values. No tag or deployment
prerequisite for merge. Do not claim rolling upgrades. Overlap requires
[mutual compatibility evidence](../../../../architecture/operations/deployment-and-release.md#rollout-and-version-skew)
and an identified reader-only release installed everywhere first.
Keep release tooling and actual deployment outside this change.

## Verification

Run dev:test on wyrd-spec credential/deployment contracts and server PG
snapshot invalidation checks. Use Rust gateway HTTP and the affected
test_gateway_admin.py journeys under the TASK-001 lifecycle. Run
test:principals:integration for schema changes. Add a focused mise cutover lane for item 3.
Preserve each pinned build:server artifact before the next build replaces
it. Fail on missing or wrong builds. Keep the same tenant on one repository
Postgres lifecycle across both builds. Record versions, stops, traffic,
writes and readback. Fail on any remaining old replica before writes.
TASK-004–006 reuse this lane for their values and rollback.

Apply shared file and Clippy caps, open baseline and evidence rules.

## Execution record

**Pinned reader-only build: `017b2df068ca3eb827faf4bb9b6d1e82900ce9ca`.**
Base and older build: `83719c25a08f9103bc653cd33ef874b097718dd0`, which is merged.
After the pinned commit, `6c2a39062f35aa82501d6a6eb00aae6516f3d3c1` changes only
doc comments in `wyrd-server-gateway/src/service.rs` and the other commits change
this file only, so the tested cutover code is unchanged. If the branch is
squashed, pin the merge commit instead and rerun the lane on it: the lane needs a
commit it can check out.

- **Design.** `wyrd-spec` owns one list of reserved identities and one of those
  this release only reads. The write documents' own `validate` refuses the
  second list, so direct credential, direct deployment and composite apply all
  close at one place; decoding, reading and deleting do not consult it. A later
  writer removes its identity from that list and gives its adapter a real
  provider binding. An inactive adapter prepares to a binding with no
  destination, client, price or operation, and is left out of model listing and
  capability discovery.
- **Item 1.** `new_identities_load_beside_a_working_tenant_and_accept_no_write`
  stores the four pairs by SQL beside a priced `openai` model and a tenant's own
  provider named `deepseek`. After the invalidation, and again after a restart's
  cold load, both model lists, prices and payers are unchanged, both models
  answer with their own keys, and the new models are neither described nor sent
  to a supplier. Administrators read every row redacted. With the discovery
  filter removed from production the journey fails on the changed offers.
- **Item 2.** The same journey submits each identity by all three routes and
  requires the refusal to name the adapter or provider, with stored rows
  unchanged, including ordinary rows submitted beside it. It refuses mismatched
  pairs, an unknown `builtin:` identity and an unknown adapter, then deletes the
  stored rows. `builtin_identities_are_read_but_not_written` and
  `inactive_adapters_match_their_identity_and_are_refused` pin the grammar and
  pairings. `test_a_built_in_that_is_not_enabled_cannot_be_written` covers the
  CLI and the Python SDK.
- **Item 3.** `mise run test:gateway:cutover 83719c25a0 017b2df068` passed. It
  ran two replicas of each build for one tenant on one Postgres, upgraded, then
  rolled back. At each of the three stops traffic closed, the last open call
  finished, both replicas exited 0, and no process, port or database session
  remained before the next start. Ordinary admin writes and refusal of all four
  identities were checked before traffic returned, and the supplier heard
  nothing in between. Record:
  `target/cutover/record-83719c25a0-017b2df068-reader-passed.json`, SHA-256
  `886fcbf6ccafe7195afa45ed441a86008952bcd63e055eaf4990f9df4317f1fb`.
- **Build provenance.** Each build runs in a checkout named after its commit.
  The compiler writes that directory into the executable, and the lane requires
  it to name exactly the requested commit, whatever is recorded beside it. This
  needs no server change, so older commits prove themselves too. Every run first
  swaps the two real servers, with matching digests, and requires refusal; it
  also refuses a missing, altered, mislabelled or unproven one. A swapped server
  put in the real artifact directory stopped the lane with "compiled from".
- **Records.** A record's name holds the enabled adapters and the outcome.
  `--enabled deepseek` against this reader failed as required, wrote
  `record-83719c25a0-017b2df068-deepseek-failed.json`, and left the passing
  record's SHA-256 unchanged.
- **Rollback order.** The lane and the guide close traffic, let open calls
  finish, remove the new configuration while the newer build still runs, then
  stop it and start the older one.
- **Not proven here.** A reader-only build cannot store a new identity, so the
  lane's removal step ran with none to remove. TASK-004 to TASK-006 must prove it
  with their own adapters. Rollback with new rows still stored and rolling
  upgrades are not claimed.
- **Finding.** A stopping server cancels the gateway calls it still holds; it
  does not finish them. This is existing, tested behavior, and why traffic
  drains before `SIGTERM`.
- **Reuse.** TASK-004 to TASK-006 run
  `mise run test:gateway:cutover <pinned reader> <writer> --enabled <adapters>`.
  The writer must accept those adapters and refuse the rest.
- **Guide.** "Upgrade to a new release" and "Go back to the old release" in the
  team deployment page.
- **Rustdoc.** `put_credential`, `prepare_credential` and `pricing_view` state
  their cancellation and retry behavior, including that a credential commit
  precedes cache warming. `6c2a39062f` corrects the retry text: only a managed
  secret is sealed again, and a repeat sets `rotated_at` only when the
  credential is already stored.
- **Commands on `017b2df068`, base `83719c25a0`, all exit 0.** `dev:test` for
  `wyrd-spec` gateway (27) and `wyrd-gateway` (131); `wyrd-server-gateway --lib`
  under Postgres (117); `test:gateway:native` (34 Rust including `identities::`,
  11 Python); Clippy `-D warnings` on `wyrd-spec`, `wyrd-gateway`,
  `wyrd-server-gateway` and `wyrd-testing`, all targets and features;
  `fmt:check`, `lint:workspace:governance`, `py:lints`, `docs:check`,
  `git diff --check origin/main HEAD`.
- **Commands on `6c2a39062f`, all exit 0.** `fmt:check`, Clippy `-D warnings` on
  `wyrd-server-gateway` with all targets and features,
  `lint:workspace:governance` (base `83719c25a0`) and
  `git diff --check origin/main HEAD`. No behavior changed, so no behavioral or
  cutover run was repeated.
- **Commands before the merge, not rerun.** On `1ff94ad365`: workspace `lints`,
  `codegen:check`. On `70a21e277e`: `test_gateway_admin.py` (11),
  `test:principals:integration`, `check:deps`. Earlier: `py:typecheck`,
  `ui:check` (199).
- **Baseline.** No required check failed on the candidate, so no base comparison
  was needed.
