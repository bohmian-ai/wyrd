---
id: TASK-007-remediation
kind: implementation
status: complete
spec: SPEC-verification-storage
spec_revision: 2
requirements: [REQ-001, REQ-003, REQ-011, REQ-015]
depends_on: [TASK-004]
---

# Authorize Scribe live listings before capture and reuse that decision

Repair [007](TASK-007-discovery.md) on its open branch before its independent
PASS or merge. Start from the delivery candidate `56c9d06ac`, the Round 4
findings recorded at `1a1e22946` and the in-flight F2/F7 edits. Pin the
actual starting diff including unstaged work. Use `4fa28d593` to distinguish
007 additions from existing owners. This is a separate repair assignment
within the same delivery. Do not merge 007 to start this task. Review and land them together. The [remaining delivery](TASK-001-hosted-restart.md#after-007) follows both.

The [approved spec](../spec.md#readers-and-downstream-work),
[selection rules](../design/notes.md#selection-and-access) and
[grant mapping](../design/sql-grants.md) stand. Keep the two execution
sources, four logical rights, caller filtering, shared Verify and Query
selection, pruning, Gate accounting and restricted diagnostics. Preserve
closed findings and 007's serving-only inventory for 008. No change to
public APIs, storage, roles, rollout or the analytical reservation protocol.
Under REQ-001 only the private peer exchange changes. Reject incompatible
listings. Keep the ordinary hosted path safe through the isolated repair.

## Ownership and deletion list

**Oracle establishes caller authority once.** Keep
`AuthorizationBoundary::for_query` on `PlannedSqlCut` and its canonical
digest for dispatch, stages and audit. Derive SYSTEM only from
`PrincipalKind::System`. Preserve tenant, operation, revision, ceilings,
managed parent scope and contributing grants. Include the pinned physical
`PinnedSealedTable.table_uid` for each source even when
`ExecutionAccess::identities` supplies logical rights. Bind both to the
digest. Never turn an internal physical UID into a caller grant. Use the
[existing checker and freshness rules](../../../../architecture/bifrost-design.md#L2689).
Scribe checks the delegated decision against local facts. It does not
resolve roles or infer authority from the cluster certificate.

**Move validation to the existing listing.** In `oracle_impl.rs` route
the planned boundary through both the template probe and normal
`discover_live_routes`, including retries. Reuse a probe only for the
same authority, cut, attempt and scope. In `oracle/tail_discovery.rs`,
`live.rs`, `RegistryTailStreamDiscovery`, `TonicTailReadTransport` and
`wyrd.v1.proto`, replace the pending digest-only listing input with the
bounded canonical boundary. No parallel digest input or fallback. Share
one admission path in the existing Oracle/server composition above
`FetchLiveTailService` for `ScribeTailGrpc::list_active_streams`,
`list_participant` and `discover_single_local`. Keep ingest independent
of Oracle. Pass only validated capture facts down to ingest. Supply the
existing Scribe handle at the two composition sites, `wyrd-server-bifrost/src/compose.rs`
and `wyrd-server/src/grpc/mod.rs`, which currently pass only `tail_service()`.
Use its catalog and local stream identity. Keep direct fixture calls in
`tail_rpc/fixtures.rs`, `follower/tests.rs` and `wyrd-testing/src/bifrost/cluster.rs`
out of the production admission path and out of authorization evidence.

Apply the [receiver checks](../../../../architecture/wyrd-security-posture.md#L1262)
before `FetchLiveTailService::capture`, including empty listings. Bind the
request to the frozen target and local stream incarnation, query attempt,
deadline, protocol, request body digest and bounds. The old listing
has no target fence, version or body binding. Carry these on the private
request, covering the binding, attempt, scope, expiry, target and canonical
boundary. Compare against the receiver's own node, epoch and supported
version before accepting. Keep `PEER_PROTOCOL_VERSION = 6` for both
listing and fragment. Replace the v6 dispatcher comment with the new
listing and digest semantics. Keep membership `TAIL_PROTOCOL_VERSION = 1`.
Do not accept a v5 or missing listing context.

Stage each listing or fragment security refusal once through the existing
`Scribe::fragment_security_audit()`, including early adapter failures.
Use the system-owner chain until trusted receiver state binds the tenant,
then only that bound tenant. Never attribute from request bytes. Preserve
nonblocking audit and scrubbed errors. Reject malformed context,
tenant/table mismatch, uncovered operations, invalid grant sets, missing
managed scope and unauthorized raw reads before catalog access. Compute
the digest at the receiver. Collapse `validate_locally`, `grants` and
`covers` into one local validation followed by one physical UID comparison.
Remove the repeated grant evaluation and the published-source shortcut
around physical identity. Reuse `ExecutionGrant` and the approved mapping.
History-only assembly may read its lifecycle under exactly the contributing
history rights. It gives no independent summary access.

**Resolve identity before live access.** A name is insufficient.
`TenantTableBinding::resolve` qualifies names, while
`BifrostCatalog::create_table_locked` mints a physical UID at registration.
Use Scribe's own catalog. Compare the registered UID to the pinned UID
before opening metadata or taking a capture. Reuse listened `CurrentEntries`
by tenant and FQN. A full registration supplies its UID. On a UID miss,
use `read_cut_cached_for_bindings` once for UID and metadata location with
the planner's freshness floor (deadline minus maximum query duration).
Preserve the UID alone in the existing listened registration slot when
full facts are absent. A UID-only entry cannot answer a fingerprint or
layout request or overwrite a full registration. Use the existing generation
fence, definition eviction and listener reset. Ordinary publication evicts
the cut but must leave the UID usable even on a Scribe that never writes.

| Receiver state per table and attempt | Listing SQL | Normal fragment SQL |
|---|---:|---:|
| Cold UID and cut, including disconnected listener | 1 | 0 |
| Known UID and schema or usable metadata reference | 0 | 0 |
| Known UID only after publication | 0 | At most 1 on first use |
| Locally invalid request | 0 | 0 |

Carry the UID and, when available, the matching schema or immutable
metadata reference with the capture. Never retain the cut's hot files. Defer the document read until an
authorized fragment needs it. For UID-only hits without a usable reference,
resolve UID and metadata location together on first fragment use and check
that UID again. Share the result within the capture, including concurrent
fragments, through the existing catalog metadata cache and capture lifetime.
Keep schema reads behind fragment validation. Empty listings never need
schema IO. A fingerprint mismatch allows one forced fresh `read_cut`,
bypassing both caches. Reject a changed UID before opening the document
and reject a second fingerprint mismatch. Retain no stale refill.

Simplify `bifrost_catalog/assignment.rs` accordingly. Remove the pending
four-way `assignment_table` cache join and eager `read_assignment_table`
metadata load. Preserve existing `assignment_schema` callers. Remove
fragment-time `table_uid` and redundant registration/schema lookups from
`ScribeFragmentExecutor::authorize_table` and `ScribeTailResolver`.
Charge a cold miss even for an empty listing. Return its publication
revision without a retained capture. No new RPC, role query, Vault wait,
per-row lookup, additional leader cut or verification statement. Keep
[REQ-015](../spec.md#cost-of-changed-reads) discovery at 0 PostgreSQL,
1 Bifrost, 1 wave. Account separately for Bifrost's internal catalog work.

**Enforce continuity on use.** Keep the existing `RetainedCapture` lifetime
and [publication and retry rules](../../../../architecture/bifrost-design.md#L890).
Retain the locally computed digest, validated physical identity and any
schema reference with the query, tenant/table, capture ID and expiry. Replace
`authorizes` plus a separate schema lookup with checked access to those
facts. Require every assignment to match before plan decode or provider
access. Preserve peer verification, assignment, manifest, projection,
fence, deadline, resource, refusal audit and release checks. Never reopen
live state after loss. In `RegistryTailStreamDiscovery::admit` remove
first-error-wins where it can mask a refusal with unavailability or stale
identity. Release sibling captures and fail closed in either roster order.
Keep genuine availability and stale-cut behavior.

Delete `PeerTicketClaims.authorization` (pending tag 17), its dispatcher
clone, `DispatchContext.authorization`, `CutAuditInput.authorization`,
the authorization half of the `live_dispatch` tuple and default/None fields
in dispatcher, cancellation and peer-authority fixtures. Keep the existing
fragment permission digest. Remove fragment boundary decoding, recomputation
and policy checks. Drop the corresponding `ScribeFragment.authorization`
copy and `request_with` tenant rewrite. Remove obsolete comments and digest-only mock listings.
No second registry, ticket scheme, cache or permission service.

## Acceptance and execution record

Record the tested revision, exact selectors, observations and limits under
these items. Reuse [007 evidence](TASK-007-discovery.md#acceptance) outside
the changed path. The unpinned Round 4 draft is historical, not proof of these changes.

1. **REQ-001, REQ-003, REQ-011.** Adapt `boundary.rs` cases for ordinary, summary,
   history-only, mixed and raw sources. Check the actual context constructor
   with SYSTEM and an unrevisioned User. A valid history-only cut succeeds,
   while a wrong tenant, unrelated grant, missing required scope or changed
   physical UID fails at its owning check. Keep digest sensitivity to
   revision, ceilings, parent and source changes. Remove the test-only
   `admitted` replica of production policy. Trace both discovery calls in the
   same planned attempt. Reuse the fresh-attempt template proof, checking that
   a cache hit lists under the current caller and a replan cannot reuse a
   prior capture. Keep probe reuse within the same attempt for equal scopes.
2. **REQ-011.** Adapt the two `scribe_tail_` transport cases and existing
   local routing case. Keep fence and elapsed-deadline refusals in
   `the_local_participant_is_routed_by_identity_and_fence` without a database.
   Use the registered table in `scribe_tail_tonic_lists_seeded_partition`
   for the successful in-process counterpart via local discovery alongside
   the remote call. Reuse `published::tls_node_selects_local_sources_per_statement`
   for combined TLS routing in 008. In
   `scribe_tail_listing_trusts_the_peer_and_scopes_to_the_table` replace
   unregistered successes with authorized registered idle bindings and
   remove the claim that the peer certificate grants table access.
   An unknown registration fails closed. A valid empty listing reports
   its revision without retaining anything.
   For rejected populated and empty requests observe no capture attempt,
   partition bytes, revision or retained handle. A zero retained count alone
   misses a capture that was opened and dropped.
   At the in-process admission owner combine a successful sibling,
   a refusal and an unavailable peer in both error orders. Require fatal
   refusal and release of the successful sibling in both. Check a wrong
   target, fence, version or body binding before capture. Observe one
   scrubbed system-owner refusal for a mismatched tenant and no audit
   attributed to the supplied tenant.
3. **REQ-011.** In `peer_network/security.rs` remove `reauthorize`,
   `ScribeFragment::reauthorized` and the hand-flipped SYSTEM success path.
   Move malformed boundary permutations out of `leaf_predicates_round_trip_and_execute`
   to item 1. Keep one real authorized capture and successful fragment,
   then reuse it with a different valid parent or principal digest. Refuse
   before plan decoding and provider access even with valid assignment
   fields. Observe the admission result and absence of downstream work,
   not merely an empty result. Preserve existing
   foreign, expired, released and substituted capture checks. Consolidate
   `a_managed_table_needs_its_row_scope` and `stored_executions_open_for_system_alone`
   around those distinct assertions. Retire `ingest_managed_row` and `json_digest`
   if their last consumers move. Do not recreate the matrix over RPC.
4. **REQ-015.** Replace the fragment-only window in
   `an_uncached_table_costs_a_fragment_one_catalog_statement` and
   `fragment_statements` with a receiver measurement spanning listing and
   fragment, excluding setup. Assert cold 1 + 0, warm 0 + 0, local rejection
   0, wrong registered UID at most one lookup and no capture, and empty
   cold exactly one lookup without object reads. On forced fingerprint
   refresh accept a matching schema for the same UID, reject a replacement
   UID even with a matching schema and reject a second fingerprint mismatch.
   Force a real cold miss with `evict_current_definition` and `evict_cut`.
   On an idle Scribe repeat a listing after publication without an edit.
   Assert zero listing SQL there. Exercise the UID-only first-use bound
   on a populated capture at the catalog owner.
   Verify a definition edit or listener loss prevents stale UID reuse.
   Include a known SQL hit, real returned rows and a repeat
   fragment to expose double resolution. Reuse 007's unchanged page counts
   at 1 and 50 and scan plans. Record moved waits and refresh separately.

Use [shared checks](TASK-001-hosted-restart.md#delivery-order-and-shared-evidence).
Select changed owner cases with exact `dev:test` filters. For real transport
reuse the 007 serialized Oracle selector with `-P journey --test-threads 1 --run-ignored=all`
and exact names only, through the repository Postgres wrapper. Select only
the affected `server_transport` cases. Run applicable static and protocol
generation checks once. Keep distributed row filtering, revocation across
surfaces, browser and SDK journeys in 008 items 3, 5 and 6. Record independent
repair review against the combined candidate before activation.

### Execution record

Tested revision: `986c9f3f60149d398c8e356bf450dabd824a543c`, on top of
`1a1e22946`. The starting diff was the uncommitted Round 4 repair of F2 and F7
in the delivery worktree. That draft's own record, the "Repair of review
round 4" section of [007](TASK-007-discovery.md), is superseded by this one.
A pointer to this record now replaces it there.

The owner tests, `fmt:check` and `git diff --check` ran on the commit. The
journeys and the other static checks ran just before it, on the same content.

| Command | Result |
|---|---|
| `mise run dev:test -- bifrost-oracle 'test(/oracle::boundary::/) + test(/oracle::follower::/) + test(/oracle::dispatcher::/) + test(/oracle::preparation_cancel_tests::/) + test(/oracle::peer::/)'` | 44 passed |
| `mise run dev:test -- bifrost-ingest 'test(/scribe::tail_rpc::/)'` | 11 passed |
| `mise run dev:test -- wyrd-server-bifrost 'test(/oracle::tail_admission::/) + test(/oracle::tail_discovery::/) + test(/oracle::peer_authority::/) + test(/oracle::peer_service::/)'` | 12 passed |
| `mise run dev:test -- wyrd-server 'test(/grpc::scribe_tail::/)'` | 1 passed |
| `mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p bifrost-storage --lib --features test-support --no-tests=fail -E 'test(/bifrost_catalog::assignment::/) + test(/production_pin_tests::/)'` | 11 passed |
| `cargo nextest run --locked -P journey --test-threads 1 --run-ignored=all --no-fail-fast -p wyrd-testing --test oracle --no-tests=fail -E 'test(=peer_network::security::a_listing_settles_what_its_fragments_reuse) + test(=peer_network::security::leaf_predicates_round_trip_and_execute) + test(=peer_network::security::peer_context_refusals) + test(=published::tls_node_selects_local_sources_per_statement)'`, through `mise exec` and `with-test-postgres.sh` after `db:migrate:all:inner` | 4 passed |
| The same with `--test server_transport -E 'test(/::scribe_tail_tonic_lists_seeded_partition$/) + test(/::scribe_tail_listing_trusts_the_peer_and_scopes_to_the_table$/)'` | 2 passed |
| `mise run fmt:check`, `mise run lints`, `mise run check:deps`, `mise run check:tenant-isolation`, `mise run lint:bifrost:file-lines`, `mise exec -- git diff --check HEAD~1` | passed |
| `mise run codegen:check` | passed, no generated file changed |

`codegen:check` and the SPA build before the `server_transport` run need the
pinned pnpm 11.4.0 first on `PATH`. Both first failed on this machine's own
pnpm 9 with `packages field missing or empty`, before any test ran.

**Item 1, authority.** `AuthorizationBoundary` takes SYSTEM from
`PrincipalKind::System` and carries each source's pinned physical UID beside
its grants, all inside the digest. `an_unrevisioned_user_is_not_system` goes
through the actual context constructor. `a_peer_refuses_an_incomplete_boundary`
and `a_peer_refuses_grants_of_another_source` hold the malformed permutations.
Both listing calls of an attempt, the template probe and the normal discovery
with its retry, take `planned.authorization`. In
`tls_node_selects_local_sources_per_statement` a second reader now takes the
warm path, so a listing taken under the reader who warmed it would be refused.

**Item 2, listing admission.** `TailAdmission` is the one path for the RPC,
`list_participant` and `discover_single_local`.
`a_received_listing_is_judged_before_any_capture` sends 14 requests covering
context, version, node, epoch, expiry, body, boundary, tenant and table. Each
ends with no capture attempt and one audit without a tenant. The transport
case refuses an unregistered table, another tenant's table and a certificate
alone, and the capture-attempt count does not move. An authorized idle table
answers and retains nothing. `a_refusal_outweighs_an_outage_in_either_order`
also requires the successful sibling's release.

**Item 3, continuity.** Fragments use the capture's own `RegisteredTable` and
digest. In `a_listing_settles_what_its_fragments_reuse` a fragment that read
successfully is sent again under another valid principal's digest. It is
refused with `capture was taken under another authority`, at no statement and
without executing. Tag 17 and the rest of the deletion list are gone.

**Item 4, receiver cost.** `a_listing_settles_what_its_fragments_reuse` counts
SQL inside the listing and fragment spans of the receiving Scribe, over the
real peer listener:

| Receiver state | Listing SQL | Fragment SQL |
|---|---:|---:|
| Cold UID and cut | 1 | 0, and 0 on repeat |
| Warm | 0 | not measured separately |
| UID known, cut and definition dropped | 0 | 1, then 0 on repeat |
| Incomplete boundary | 0 | no capture |
| Another registered UID | 1 | no capture |
| Cold and empty | 1, no document read | nothing retained |
| Idle Scribe after another's publication | 0 | not applicable |

`a_fingerprint_mismatch_reads_one_fresh_cut` covers the forced refresh, the
replaced UID and the second mismatch.
`a_node_that_lost_its_listener_reuses_no_identity` covers listener loss.

**Falsifiability.** Each temporary production fault below failed its owner
test. The files were then restored and matched their earlier checksums.

| Fault | Failing test |
|---|---|
| Any reader opens stored executions | `an_unrevisioned_user_is_not_system`, `a_peer_refuses_grants_of_another_source` |
| A capture ignores the fragment's digest | `a_capture_authorizes_only_the_permission_digest_it_was_taken_for` |
| The listing context is not verified | `a_received_listing_is_judged_before_any_capture` |
| A refusal ranks with an outage | `a_refusal_outweighs_an_outage_in_either_order` |
| A resolved UID is not kept | all three `bifrost_catalog::assignment` tests |
| The pinned UID is not compared | `a_pinned_table_resolves_for_at_most_one_statement` |

The journeys were not run under a fault.

**Moved waits and refresh.** The one catalog read of a cold table moved from
the first fragment to the listing, where an empty listing now pays it too. It
is the shared read-through cut lookup. The metadata document is still read on
first fragment use, once per capture. A fingerprint mismatch adds one uncached
`read_cut` in the fragment, shared by the capture's fragments. No other wait
was added.

**Limits.** 007's page counts at 1 and 50 rows and its scan plans are reused,
not rerun. Distributed row filtering, revocation across surfaces, and browser
and SDK journeys stay with 008. No benchmark, full journey lane or `gate` ran.
Independent review of the combined 007 candidate is still open.

#### Repair of review round 5

Tested revision: `1ce030efc79abd79a211dcf06c42ab3bd7d50720`. It repairs F8 to
F10 of [review.md](../review.md). The checks ran just before the commit, on the
same content. Results above stand for everything else and were not run again.

| Command | Result |
|---|---|
| `mise run dev:test -- bifrost-oracle 'test(/oracle::follower::/)'` | 17 passed |
| `mise run dev:test -- wyrd-server-bifrost 'test(/oracle::peer_service::/) + test(/oracle::tail_admission::/)'` | 6 passed |
| `mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p bifrost-storage --lib --features test-support --no-tests=fail -E 'test(/bifrost_catalog::assignment::/)'` | 3 passed |
| `cargo nextest run --locked -P journey --test-threads 1 --run-ignored=all --no-fail-fast -p wyrd-testing --test oracle --no-tests=fail -E 'test(=peer_network::security::a_listing_settles_what_its_fragments_reuse) + test(=peer_network::security::leaf_predicates_round_trip_and_execute)'`, through `mise exec` and `with-test-postgres.sh` after `db:migrate:all:inner` | 2 passed |
| `mise run fmt:check`, `mise run lints`, `mise run check:deps`, `mise run check:tenant-isolation`, `mise run lint:bifrost:file-lines`, `mise exec -- git diff --check` | passed |

**F8, audit.** A missing capture is audited on the tenant that an earlier
assignment's capture bound, and on the system chain only when none has.
`FollowerResolutionError::Refused` separates an assignment that contradicts the
registered table (its fingerprint, columns, filter or outputs) from an
operational `Fault`. Only `Refused` stages an audit, once, on the bound tenant.
A table dropped or replaced after its capture stays operational: this Scribe
resolved that UID itself, so the leader claimed nothing false.
`a_missing_capture_is_audited_on_the_tenant_already_bound` and
`scribe_fragment_failure_classes_survive_to_dispatch` compare the exact audits.
`scribe_resolution_failures_keep_their_class` proves the class at its source.

**F9, failed reads.** `RegisteredTable` keeps the outcome of its first read and
of its forced one, failures included.
`a_fingerprint_mismatch_reads_one_fresh_cut` fails each read with a replaced UID
and with a missing document. Two concurrent calls and a later one cost one
statement in all four cases. Only a load whose caller was cancelled starts anew.

**F10, receiver cost and order.** `a_listing_settles_what_its_fragments_reuse`
now requires ids 0 to 7 from every fragment. The warm row of the table above is
measured: listing 0, fragment 0. Refusals, each once and at no statement:

| Fragment | Refused as | Providers resolved |
|---|---|---:|
| Undecodable plan, own authority | `request fails its preflight` | 0 |
| Undecodable plan, another authority | `capture was taken under another authority` | 0 |
| Valid plan, another authority | `capture was taken under another authority` | 0 |
| A column the table lacks | `assignment contradicts the registered table` | 1, plan not decoded |

The valid fragment moves the resolver and decode counters by one each. They
are the follower's existing counters, now readable under `test-support`.

**Falsifiability.** Each temporary fault failed its test and was reverted, with
checksums compared:

| Fault | Failing test |
|---|---|
| A missing capture is always audited without a tenant | `a_missing_capture_is_audited_on_the_tenant_already_bound` |
| `Refused` is not audited | `scribe_fragment_failure_classes_survive_to_dispatch` |
| The first read's failure is not kept | `a_fingerprint_mismatch_reads_one_fresh_cut` |
| The forced read's failure is not kept | `a_fingerprint_mismatch_reads_one_fresh_cut`, 3 statements for 1 |
| An undecodable plan is refused before the capture is checked | `a_listing_settles_what_its_fragments_reuse` |

**Limits.** No proto or transport file changed, so `server_transport` and
`codegen:check` were not run again. Independent review of this repair is open.
