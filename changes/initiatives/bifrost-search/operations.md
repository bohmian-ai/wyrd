# Publication, authorization and maintenance

[Initiative](design.md) · [Writer](storage.md) · [Delivery order](roadmap.md)

## Durability and activation

Keep [Scribe](../../../architecture/bifrost-design.md#ingest-scribe)
acknowledgment at WAL fsync and batch fence commit. No payload parsing
for search, indexing, coordination, Vault, audit durability or additional
object wait in that path. WAL, live data and staging runs remain canonical.
Build optional children on final hot objects, bulk parts and ordinary
Forge rewrites. Preserve tenant sealing, the existing snapshot, lineage,
delete evidence, retained definitions and object reclamation. Promotion
of an immutable object retains its bytes. Replacement rebuilds from
surviving values. No second publisher.

Amend the [Bifrost owner](../../../architecture/bifrost-design.md#table-versions-and-publication)
before approving the storage specification. Define the three layouts
together in `WYRD_2026_12_1` after confirming the ID is free on the
integrated OLAP pin. Preserve the existing frozen edition contracts.
Use the [shared registry](../../../crates/vala/bifrost-storage/src/vortex/edition.rs)
and one write edition. Verify native and Arrow reads, Oracle participants,
all writers, Forge and recovery against the same build before publication.
Refuse unsupported formats and peer operations. No rolling upgrade
protocol, separate reader deployment or edition toggle.

Create managed logs with body postings and trace lookup. Create spans
with [the managed defaults](telemetry.md#a-table-describes-the-content),
including declared Variant input and output paths for sharing, ordinary
message postings, exact trace, incoming-link and conversation keys.
Include [gateway request histories](telemetry.md#gateway-request-histories)
in the same first release. Default storage eligibility applies only to
already captured arrays. Preserve capture settings, deployment isolation
and `gateway_payload:read` for projection and predicates. Withhold payload
coverage statistics from unauthorized callers. Gateway storage enables
no postings. Sensitive postings and custom layouts stay opt-in.

Storage-only paths need no message mapping. Decline sharing on insufficient
benefit or capacity without changing search eligibility. No startup edits
or pre-release data migration. Subsequent policy changes use ordinary
version-checked layout edits. Admitted batches
keep their original definition. A disabled or declined index still needs
exact evaluation. A shared history still needs lossless reconstruction.

## One authority and one resource owner

[Oracle](../../../crates/vala/bifrost-oracle/src/oracle) binds the verified
tenant, immutable sources, managed row restrictions, fields, operations,
authority generation, definition, analyzer and capture to the plan.
Participants verify the peer envelope, freshness and assigned work before
plan decode, cache lookup or I/O. Refuse unsupported operators before
dispatch. Reject stale authority on replay and before further output.
Stage each permission decision on the existing nonblocking audit outbox
at its own boundary. Keep execution and publication lineage separate.

Use the existing [admission, memory and immutable range cache](../../../architecture/bifrost-design.md#admission-and-memory).
One slot per participating node. Query ceiling
`clamp(bifrost_budget / 2, 256 MiB, bifrost_budget)` competes in the
shared process root. Oracle spill is bounded by `scratch_limit / 2` and
the actual process ledger. No new pool, worker, Scribe spill or follower
service. Reserve before pattern compilation, growth, decode, merge,
exchange, payload or response allocation. Propagate deadlines including
queueing. Release captures, streams, scratch and grants on every exit.

Keep the existing existence check before the first cached range per
object. Charge cached bytes and coalesce adjacent reads within the grant.
Reuse metadata by immutable identity. Keep statistics and decoded content
local to the authorized query. No persistent prompt cache or resident trace
directory. Cached state never bypasses authority or object validation.

Check cancellation between granules, before each payload I/O submission
and at the first counter below reached per worker since the last check.

| Work | Maximum uninterrupted interval |
|---|---:|
| Analysis, variable-width comparisons, checksums or reconstruction | 64 KiB |
| Decoded postings or fixed-width entries traversed | 8,192 |
| Expansion terms examined | 1,024 |
| Candidates scored | 1,024 |

Apply through long tokens, sorting, prefix walks, merging, replay and the
last interval before exit. Split noninterruptible work into bounded units.
No allocation per fixed-width posting block after setup. No per-hit lock
or poll. Disabled diagnostics incur no per-block updates, allocation,
clock read or lock. Count actual ranges and decoded blocks once across
workers. Include an exercised positive control with every zero-work claim.

## Read budgets

Per external operation, excluding connection establishment. Count the
existing permission check separately and require zero additional
permission round trips per hit. One wave means one sequential application
read. A distributed statement can contain multiple physical stages.
Batch at the server. No source or hit loop in a client.

| Read | HTTP requests | Bifrost statements | Postgres data statements on a healthy warm path | Read waves |
|---|---:|---:|---:|---:|
| SQL request or discovery across selected sources | 1 | 1 | 0 | 1 |
| Waterfall page, detail or SDK timeline, each | 1 | 1 | 0 | 1 |
| Hosted verification trace read, internal | 0 | 1 | 0 | 1 |
| Table coverage in existing table description | 1 | 0 | 0 | 1 |
| Forge job status per poll | 1 | 0 | 1 | 1 |

Use healthy listeners and zero warm catalog SQL. After invalidation allow
one coalesced catalog statement in one wave for requested definitions through
the existing owner. Never repeat discovery to fetch winners. Prove counts
at 1 and 50 rows or equivalent sizes through `StatementCapture` and
inspect indexed EXPLAIN on seeded Postgres reads for no full scan or sort.
For Bifrost inspect physical plans, stage traffic, cold ranges, overfetch
and logical decodes separately. Read waves do not bound bytes or imply
one storage request. Preserve existing pagination and terminal behavior.

## Coverage and explicit reindex

Report authorized file counts and whole-object bytes by field and operation
for compatible indexed, uncovered and incompatible files. Show live rows
separately, disabled policy explicitly, and shared versus canonical history
rows separately from index state. Distinguish immutable hot and published
objects and count each once. Aggregate from retained file evidence on the
same cut. Never expose hidden statistics. Restricted callers without
file-level visibility receive only the applicable execution mode, with
physical totals withheld. Missing optional coverage scans exactly.
A disabled index never serves a query.

Use the [tenant mount](interfaces.md#one-caller-one-operation) and table
base `/bifrost/tables/{namespace}/{name}`. Add client methods `reindex`
(POST `/reindex`), `reindex_status` (GET `/reindex/{job}`) and
`cancel_reindex` (POST `/reindex/{job}/cancel`) in Rust, Python and
TypeScript and corresponding `wyrd bifrost` management commands. Keep
maintenance off discovery and MCP. All three require current
`bifrost_table:write` and managed-table permission. Reject an unsupported
target or empty enabled policy.

- Accept a caller idempotency key, `expected_table_version` and optionally
  a half-open UTC nanosecond interval on the declared event-time field.
  Require both endpoints in order. Without a range select the table.
  Reject a range without an event-time binding. Pin a snapshot, target
  definition and intersecting published files. Select missing or
  incompatible enabled indexes, files predating the applicable sharing
  policy, or both. Use the retained definition to detect the policy gap.
  A sharing-only policy needs no text index. Rewrite a selected file
  once even if both apply. Include a whole boundary file and
  conservatively include unknown bounds. Ignore later arrivals.
- Use [Forge](../../../crates/vala/bifrost-forge/src/forge) and one forward
  migration on `vala.forge_tasks`. Preserve the [latest strategy constraint](../../../crates/vala/vala-sql/migrations/20261125009001_forge_partition_expiry.sql)
  and add `text_reindex`. Persist immutable table ID, caller key,
  canonical request, pinned plan and progress. Add a partial unique index
  on tenant, immutable table ID and caller key for that strategy. Include
  the key in the plan hash to coexist with snapshot idempotency. Retain
  row security and the exclusive table claim. No second table or queue.
- Authorize first. Look up the key before checking current version or
  selecting work. Exact replay returns the original job and current state
  after lost acknowledgment, snapshot advance or completion. Compare the
  complete canonical parameters. A different window or version under the
  key is HTTP 409 without mutation. Serialize contenders at acceptance and
  reread the winning receipt on a uniqueness race. A different key facing
  an occupied claim gets contention. New stale requests fail.
- Acknowledge only durable acceptance and claim. For an empty selection
  store a `succeeded` receipt with paired zero estimates and no execution
  or publication. Allow those zeros only for that case. Keep positive
  estimates for scheduled work. Return job ID, state, pinned version,
  selected and committed files and bytes, remaining gaps and reasons.
  Keep receipts for the lifetime of the table identity.
- Rewrite in bounded partition-local batches through the shared writer.
  Require complete enabled index coverage on replacement before publication.
  Apply sharing independently. Report shared rows and canonical exceptions.
  A canonical exception under the current policy is a valid outcome and
  cannot by itself trigger another rewrite. Retain lineage and delete evidence. Revalidate permission, definition,
  snapshot compatibility, selected input liveness and lease fence at
  commit. PostgreSQL derives lease deadlines. Compatible appends can
  proceed. Reconcile already replaced files by lineage. Never resurrect
  deleted rows or silently substitute new work.
- Stop scheduling on cancellation. Reconcile uncertain commits against
  Iceberg and durable task state before retrying or reporting cancellation.
  Keep committed progress once. Retry uncommitted work only under Forge's
  bounded policy and valid fences. Version drift requires a new request.
  Revocation, stale leases or unresolved gaps forbid success. Report
  terminal cancellation after in-flight settlement. Release every claim.
  Search remains available throughout.
