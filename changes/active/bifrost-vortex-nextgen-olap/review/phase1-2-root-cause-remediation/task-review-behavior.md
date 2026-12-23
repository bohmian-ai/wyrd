# Phase 1–2 behavior and layout review

Subject: the two `WORKING_TREE` candidates pinned in `subject.json`. Read-only
source audit; no build, test, benchmark, or production edit was performed.
References to Vortex are rooted at `/home/thorrester/Documents/GitHub/vortex`.
Wyrd source references below are repository-relative.

## Authority and boundary

Read the supplied/root and Vortex `AGENTS.md`, task-review skill, original
`specs/phase1-2-remediation.md`, structural-plan Phase 1/2 and supersession
notice, and applicable Bifrost architecture. Scope is the distributed
persisted-only proof, layout/code-width/compression contracts, original items
1/8/9/13/14 coverage, non-bulk fixture compilation, and type/backward-read
evidence. Bulk reservations/merge lifecycle and cache/read preparation have
separate specialist owners. Inspected actual Wyrd and Vortex diffs as well as
current source. Wyrd CodeGraph was used before source tracing; its path queries
did not surface the edition test file, so that uncovered file was read directly.
Vortex is not indexed; ordinary source reads were used there.

The navigation map is:

- `Oracle::build_physical_root` → `TailStreamDiscovery` → server
  `RegistryTailStreamDiscovery` → local/peer `FetchLiveTailService` →
  `ScribeHotSourceRegistry`; independently `BifrostCatalog` → `CutCache`.
- `BifrostVortexWriter` strategies → Vortex `DictStrategy` exact-slice finalizer
  → `sort_slice_values_and_remap_codes` → codes child writer; numeric logical
  compression uses `CompressionCascade`, disk wrapping belongs to Flat.
- edition file tests → V1/V2 scans; server bulk journeys → real SDK/server
  load and query; `QueryProfile` and lane/frame wrappers → query output.

## Re-audit validation

### FIND-R12-05: CONFIRMED — MISSING production distributed proof

Authority: remediation item 11; structural-plan Phase 1 warm-dispatch promise.
Starting condition: a remote/TLS Scribe roster with no live rows, an otherwise
warm physical-plan hit, and an unchanged persisted cut. Expected: a valid
distributed persisted-only proof can avoid rediscovering those routes.

`crates/vala/vala-bifrost-redux/src/oracle/tail_discovery.rs:102–110` returns
`Some(epoch=0)` only if the roster is empty or the old fast predicate already
holds. The server implementation at
`crates/wyrd/wyrd-server/src/oracle/tail_discovery.rs:289–308` proves only no
Scribes, or a matching local Scribe with no TLS and no live data. It does not
override `persisted_only_epoch`. `oracle/mod.rs:3005–3027` therefore cannot use
the new cache for the intended remote/TLS case. Its unit test at
`oracle/tail_discovery.rs:295` supplies synthetic tokens and does not exercise
production invalidation.

The root cause is that a cache entry/token consumer was added without a
production producer that owns route revocation. `CutCache` handles cut
generation/listener loss; it cannot alone represent new live rows before their
publication commits. `ScribeHotSourceRegistry::register_memtable`
(`scribe/hot_source.rs:425`) and `begin_publication` (`:579`) own those lifecycle
changes. `FetchLiveTailService::has_no_live_data_fast` (`scribe/tail_rpc.rs:682`)
uses pending count and a sticky has-entries predicate, not a distributed epoch.

Smallest complete correction boundary: extend the existing Scribe
hot-source/discovery and membership/cut owners so proof creation and revocation
cover the same frozen tenant/table, Scribe incarnation/fence, and cut. A token
must be invalidated before a new route can be omitted by a query relying on it;
cut advance, membership change, lost update continuity, and restart must remove
trust and route queries through normal discovery. Resolve the proof-use versus
revocation race at this owner; merely comparing a sampled integer before/after
an empty listing is insufficient. No new durable epoch service or per-query SQL
is authorized by the original requirement. I did not identify an existing
remote revocation protocol that already supplies this guarantee; the packet
must name its chosen existing-owner ordering, or explicitly surface a material
protocol decision instead of claiming a token-only task is complete.

Closure: a production-shaped TLS multi-node Oracle journey establishes empty
discovery, then demonstrates warm skip, actual route creation invalidation,
cut advance, changed fence/membership and loss/recovery of update continuity.
Assert rows remain visible and stale proofs do not survive those transitions;
exercise overlapping proof use and route publication. The existing
`test:bifrost:journey:oracle` task owns this environment. Focus further through
its actual nextest selector after tests exist; do not substitute synthetic
`PersistedOnlyEpoch` inputs for this seam.

### FIND-R12-06: CONFIRMED — INCORRECT numeric win threshold

Authority: remediation item 7 explicitly applies ≥10% to logical numeric
schemes. In Vortex `vortex-compressor/src/compressor/cascade.rs:441–446`, only
a winner whose string ID ends in `.pco` receives `after*10 <= before*9`; every
other winner is accepted for any shrink. Thus a logical numeric winner with a
1% improvement is retained despite the contract. The shared acceptance owner
must apply the approved threshold to affected numeric logical candidates,
while retaining the distinct Flat disk-wrapper ≥20% rule. Avoid widening the
threshold to unrelated strings or changing a frozen older-edition strategy.
Use real supported scheme/type metadata rather than treating the Pco name as
the complete numeric domain. Test immediately below and at 10% at this owner;
assert selected physical encoding and value parity in a real file for the
edition integration seam. A predicate-only threshold test does not prove live
compressor selection. Vortex has no mise task established in this review;
its AGENTS leaves execution to the user. From Wyrd, the edition file tests run
through scoped `mise exec -- cargo nextest run --locked -p vala-bifrost-redux
--lib -E 'test(=vortex::edition::tests::<actual_name>)'`.

### FIND-R12-08: CONFIRMED — DRIFT dictionary code width

Authority: structural-plan Phase 2 sorted FastLanes-bitpacked `u32` codes.
Vortex `vortex-layout/src/layouts/dict/writer.rs:713–719` chooses U8/U16 for
small dictionaries; `:756–765` materializes those widths. The same remap owner
is used by exact-NDV slice finalization (`:400–484`). Consequently low-NDV
string slices violate the declared physical contract even if logical results
remain correct. Preserve `u32` through remapping, child dtype and contracted
physical encoding at the new-edition strategy boundary. A global change to
unrelated Vortex dictionary writers or the frozen prior edition is unnecessary.
Closure: write real `WYRD_2026_12_0` files with small and larger admitted
dictionaries, inspect actual code dtype and FastLanes physical encoding after
opening the file, then verify decoded values. A layout-ID presence assertion
alone does not distinguish U8 from U32.

### FIND-R12-09 (non-bulk portion): CONFIRMED — INCORRECT fixtures

`oracle/tail_discovery.rs:275` calls `expect` on infallible `NodeId::new`;
`:279` calls nonexistent `ClusterCapabilities::default` (the closed enum in
`crates/wyrd-spec/src/vala/api.rs:1695` has explicit ScribeV1/OracleV1 variants);
`:284` calls nonexistent `TenantTableBinding::from_table_ref` (current owner
exposes facts/from_facts and resolve, not that API). Correct these fixtures
using existing valid domain construction, with real Scribe capabilities and
the binding authority. Do not add convenience constructors to production to
make invented test APIs compile. Run the actual focused test and its owning
crate test compilation after correction. The bulk specialist owns the other
bad constructors in this finding. Compilation is not TDD RED evidence.

### FIND-R12-10: CONFIRMED — EVIDENCE_GAP, with one invalid test

Authority: original items 1/8/9/13 and structural-plan Phase 2 type/custom-time
promises. Source-backed gaps:

- `vortex/edition/tests.rs:707–752` compares V1/V2 full projection, equality,
  LIKE and `>=`; the latter is not SQL `ORDER BY`. No SDK roundtrip is in this
  test. Preserve its useful projection/predicate proof and add actual ordered
  results through the SDK/server path on the same front-coded edition, with
  a reference expected result rather than V1/V2 agreement alone.
- Vortex exact admission bypasses prefix probing (`dict/writer.rs:189`) and
  finalizes with `values.len()/slice_rows <= max_ratio` (`:400–411`), including
  reconstruction/fallback (`:484`). Existing dict writer tests do not assert
  a beneficial unique prefix, 0.65 boundary, or rejected-slice fallback. This
  is missing proof, not evidence that the implemented exact algorithm is
  necessarily wrong. Assert actual admitted/rejected layout and exact values
  in real file writes at the strategy owner.
- `edition/tests.rs:422` returns raw List offsets counts, which `:584` compares
  directly to N-parent counts. Vortex List writer computes rows from
  `offsets.len()-1` (`vortex-layout/src/layouts/list/writer.rs:259`); the final
  offsets representation has N+1 entries. Correct the assertion to represent
  parent row boundaries, including the terminal offset and child element
  ranges; do not change List representation to satisfy this test.
- `edition/tests.rs:378–390` checks layout IDs and only `counter_id`/`url`
  values. It does not prove Struct/List/Map/Variant values. Existing
  backward-read test at `:188` verifies `id` and `tags`; preserve that useful
  evidence and add missing type values at the new-edition real-file seam.
  Bloom needs its functional pruning/no-false-negative behavior at its owner,
  not a redundant exhaustive Bloom suite in every layout test.
- All bulk journey physical-layout literals at
  `pg_bifrost_bulk_load_journeys.rs:1037/:1080/:2147` set `time_column: None`.
  The writer alignment fixture's explicit `wyrd_ingested_at` does not prove a
  user-declared custom time field travels through bulk policy/partitioning.
  Extend the real SDK bulk journey with a distinct declared time column;
  assert partition choice and persisted/query values honor it.
- Profile tests at `oracle/profile.rs:354` cover enabled event folding only.
  New lane bypasses in `oracle/mod.rs:2384/:2426` and settled-frame bypass in
  `wyrd-server/src/query/service.rs:278` lack focused regression proof. Test
  disabled no-allocation/no-timer behavior at the profile owner, the real
  eligible/ineligible dispatch branch at its owner, and ready-versus-pending
  stream authority changes plus frame/terminal preservation at the server
  wrapper owner. Test actual branch selection and safety results; direct
  helper calls alone do not prove live dispatch.

Use owning inline unit tests for profile/dispatch and real-file edition
integration for representation and value guarantees. SDK bulk paths use
`test:bifrost:integration:server`, whose Postgres wrapper and feature contract
are in `mise.toml:396–399/:431–433`. Do not expand into full journey suites or
new language APIs. New tests need actual names/nonempty selectors recorded
after implementation, not invented names in this packet.

### FIND-R12-11: CONFIRMED — VIOLATION rustdoc omissions

Authority: remediation item 14 and root AGENTS changed-item documentation rule.
`oracle/tail_discovery.rs:273/:283` new fixture helpers are undocumented;
`vortex/edition/tests.rs:227` fallible helper is undocumented. Document their
purpose/invariants and actual errors/panics where applicable, and audit newly
changed items in the remediation for the same requirement. This is a bounded
correction, not authorization to rewrite unrelated rustdoc. Original named
`StepTimer::record` now has documentation (`oracle/profile.rs:76`).

## Coverage and convergence

Items 1/8/9/13 are partial: source corrections exist, but tests omit the
consumer or assert the wrong representation. Item 7 remains incomplete at
numeric acceptance (disk unwrap is cache specialist scope). Item 11 remains
missing in production distributed use. Item 14 remains incomplete. Backward
read has useful source assertions; no execution is established. All runtime
rows remain unaccepted until execution evidence is bound to the candidate.

The recurring implementation pattern is closing the named API or helper
without closing its ownership/consumer seam: a token without a producer,
physical compression policy keyed only to one scheme, compact dictionary
widths despite an explicit u32 contract, and tests for nearby behavior rather
than the required user result. This diagnoses implementation incompleteness;
source cannot establish agent intent. Converge by assigning owner-complete
vertical scopes and requiring predecessor outputs to reach actual consumers
before claiming closure. These are remaining original obligations, not newly
expanded product expectations.

TDD history is unestablished. Do not manufacture historical RED or demand
production churn to recreate it. Deferred phase gates are not newly classified
as findings in this audit; they still constrain phase advancement under their
own authority.

## Authority reconciliation to retain explicitly

Architecture `bifrost-design.md:1732–1742` requires every query's execution
profile with DataFusion Time metrics and one terminal emission. The current
profile implementation disables construction when no DEBUG/non-noop recorder
exists, uses shared disabled ownership, skips timers/folding/emission, and
replaces Time with inline atomics (`oracle/profile.rs:153–190/:229/:287`).
Ordinary production with a recorder remains enabled, but this is more than an
Option storage choice. Original item 13 and structural-plan Phase 1 explicitly
authorize gating; root instruction precedence gives explicit maintainer
decisions priority. The narrow persisted-format exception at architecture
`:15–27` itself does not settle profiling semantics. The caller should record
whether explicit item-13 approval settles that conditional profile contract,
and correct contradictory owning wording accordingly; do not silently edit
architecture to bless code or add a new finding without independent validation.
