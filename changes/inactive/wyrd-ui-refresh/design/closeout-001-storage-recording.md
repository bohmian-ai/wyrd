# Shared storage recording contract

Status: source-level recording, shared adapter/composition, timestamp contract
and narrow inventory-self-recording exception approved 2026-11-30. Reuse existing
fact fields with the approved timestamp/origin changes. Saturation uses existing
mechanisms. Implementation and native verification remain required.

## Outcome

All tenant-data object writes/deletions, including Bifrost files, use one
recording implementation. Cards, Gateway, RUM and Forge do not append their
own inventory facts. storage.objects answers added/deleted-object and rolling
storage questions; PostgreSQL file_list and Iceberg retain operational custody
and reference ownership. Inventory records never authorize unsafe deletion.

## Reuse the actual owners

StorageHandle owns standalone object IO. BifrostStorage owns an Arc<dyn
object_store::ObjectStore> through which Scribe, Forge, Oracle and Iceberg IO
already pass. Bifrost already depends on wyrd-storage; adding a shared adapter
there requires no server-tier reverse dependency. CloudStore constructors are
already shared by standalone and Bifrost clients. The two existing owners
remain; do not build a third storage engine or a generic plugin framework.

Approved shared integration (2026-11-30): add a RecordedObjectStore adapter
in wyrd-storage around the existing
ObjectStore implementation. Both owners install it in production composition.
Keep existing transport policies, concurrency limits, caches and tenant/path
validation. Reads/listing delegate unchanged; mutation implementations record
their confirmed results once. Preserve atomic local-write behavior while
routing the local path through recording; StorageHandle currently has a direct
LocalSigner write path which would otherwise bypass the adapter.

One recording handle is shared by this adapter and the existing common upload
completion owner. The server supplies its existing bounded Scribe outbox
binding at composition. No dependency from wyrd-storage to wyrd-server or
vala-bifrost-redux. Move pure inventory fact/vocabulary contracts to their
wyrd-spec owner; keep Arrow projection and Scribe routing in the existing
server/Bifrost owners. Do not add another queue, WAL, database event ledger
or a custom single-implementation trait hierarchy to connect them.

## Recorded effects

| Operation | Fact |
|---|---|
| Successful put/create | completed object with actual accepted size |
| Server-managed multipart | one completed fact after successful final completion, not per part |
| Presigned single/multipart upload | same fact after shared completion verifies the resulting object; creating a URL is not completion |
| Confirmed delete | deleted fact for that exact physical object |
| Bulk/prefix delete | facts for confirmed member results; a partial failure is not a successful deletion of every member |
| Copy/move/replacement | destination creation and corresponding confirmed source/replaced-generation lifecycle facts |
| Failed/uncertain operation | no invented successful fact; existing owner retry/reconciliation resolves actual outcome |

Presigned transfer bypasses server ObjectStore calls. Its one unavoidable
integration is the common upload completion owner, not every cloud provider
or route. Direct server File publication and source-map/capture writes must
also use the recorded backend rather than keep separate inventory emitters.

Reuse existing fact fields and ownership bindings: backend, storage_path,
completed/deleted state, size, content metadata, origin and optional Card/upload
attribution. Reuse intake/upload/publication identities for replay. recorded_at
is the confirmed-effect time and is preserved on replay; wyrd_ingested_at remains
server-managed Bifrost acceptance time. Tenant isolation comes from the trusted
binding and existing managed columns, not a new caller-supplied tenant column.
Physical accounting uses backend/storage_path; do not invent generation columns,
a new event-ID framework or a second resource-class field from the earlier sketch.
Scope and origin come from trusted composition, never a caller bypass flag.

Bifrost data/metadata origins must remain distinct from standalone objects so
Parquet is not billed as standalone storage. Delete accounting is per physical
object rather than only a synthetic Card-wide tombstone; keep existing Card
deletion/replay semantics where they protect the domain lifecycle, without
using that domain fact as a substitute for successful individual effects.

## Approved Bifrost origins

Approved 2026-11-30: extend existing ObjectOrigin with BifrostData for Parquet
data/delete files and BifrostMetadata for Iceberg metadata/manifests. Preserve
existing origins. Use the existing origin column, not another classification
table or duplicate resource-class column. Trusted server composition supplies
the origin; callers cannot select a billing category. Both new origins count
toward total physical storage but not standalone-object storage charges.
Bifrost persistence is included in ingress pricing. The approved exclusion for
storage.objects' own backing files still applies.

## Approved standalone origins

Approved 2026-11-30: existing RumSource and GatewayCapture origins are
standalone storage, like retained Card/Artifact/File objects. Source-map files
translate minified browser error locations; Gateway captures retain configured
binary request/response content. Their file bytes do not consume Bifrost ingress
allowance. Their separate associated RUM/Gateway Bifrost records count toward
Bifrost ingress, with that record persistence included. Never meter the captured
file bytes a second time as Bifrost ingress. Provider spending is independent.

## Approved deletion ownership and deployment constraint

Approved 2026-11-30: do not configure provider bucket age-expiration rules
for completed Wyrd-managed objects. Deletion must pass through its Wyrd owner
and shared recorder: existing Forge cleanup for Bifrost retention, explicit
admin deletion for Cards/Files. Existing provider cleanup of incomplete multipart
uploads remains allowed. This does not add bucket-event listeners, another
reconciliation system or an automatic Card/File expiration scheduler.

The inventory cannot observe an out-of-band physical deletion merely because
it wraps Wyrd IO. Operator bucket configuration must preserve this ownership
boundary; do not claim the shared recorder captures arbitrary external changes.

## Approved timestamp contract

Approved 2026-11-30: reuse existing recorded_at for the confirmed storage
creation/deletion event time, preserved when the same event is replayed.
Storage-time accounting uses that timestamp. Every table already receives
wyrd_ingested_at automatically: the PostgreSQL-clock Bifrost batch acceptance
time. It remains the ingestion timestamp, not the storage-effect timestamp.
Do not add occurred_at or a third timestamp. Reconcile existing recording-time
producers with this event-time contract at their shared owner; do not claim
historical reconstructed rows have an exact effect time when it is unknown.

## Batching and failures

Approved saturation behavior (2026-11-30): reuse existing bounded outbox
reservations/staging and per-tenant batching. No new queue, journal,
coordinator or separate admission mechanism. The
adapter does not send or await one Scribe append for every IO. Reserve event
capacity before starting a server-controlled mutation using the existing
nonblocking reservation facility; queue saturation fails before that mutation
rather than silently shedding its event. Return the existing retryable capacity
error; background maintenance uses its existing retry owner. This is infrastructure
capacity handling, independent of optional budget rejection. Presigned bytes may already exist
when completion is called; retain existing upload completion/reconciliation
responsibilities instead of pretending that refusing completion undoes them.

Do not add per-operation PostgreSQL rows, fsyncs or new Scribe acknowledgment
waits. Do not promise atomic cloud mutation plus inventory append: the
existing pre-Scribe acceptance loss boundary remains, and WAL only recovers
facts Scribe accepted. Any stronger crash guarantee is a separate specification
decision, not a hidden second journal. Keep existing authorized completion
acknowledgment contracts until their owner explicitly reconciles the move.

## Inventory self-recording: approved narrow exception

A normal storage.objects append eventually produces inventory Parquet and
Iceberg metadata. Logging each of those writes back into the same table
produces more backing objects and another round of events indefinitely.
Batching lowers amplification but does not terminate this loop. AWS documents
the analogous access-log-to-source recursion in its S3 logging guidance.

Approved 2026-11-30: treat ONLY storage.objects' own physical backing files as
inventory infrastructure: persist/maintain them using their existing Iceberg
and cleanup ownership, exclude their mutations from this automatic event
stream and exclude them from tenant billing. Every other Bifrost table remains
recorded, as do Cards, artifacts and files. This is selected through a trusted
inventory-table binding, not an arbitrary runtime skip flag on caller requests.

This approved exception supersedes the earlier literal all-objects requirement
only for this table's own backing infrastructure. storage.objects remains the
source of truth for all other managed object lifecycle facts and storage usage.
Its own backing files are internal accounting overhead, excluded from tenant
billing and inventory-derived totals; existing Iceberg maintenance still manages
their physical lifecycle. No separate inventory backing is required.

Reference: https://docs.aws.amazon.com/AmazonS3/latest/userguide/enable-server-access-logging.html

## Integration and proof

1. Define inventory fact schema/origins and the shared recording handle.
2. Install the adapter under StorageHandle and BifrostStorage; connect verified
   upload completion and preserve backend/local semantics.
3. Remove duplicate producer inventory writes. Route all maintenance deletes
   through the same recorded mutation boundary, without altering Forge proof,
   fence or snapshot safety.
4. Update inventory queries for physical object identities/retries/deletion effects;
   feed current/rolling usage and existing policy snapshots from that source.
5. Reuse owner fixtures for put, multipart finalization, replay, partial bulk
   delete, uncertain outcomes and all backends. Use existing journeys to prove
   Card/Bifrost/retention producers need no separate recording and Bifrost
   files never enter standalone-object billing. Verify bounded batch writes,
   unchanged operational custody/reference behavior and the chosen self-record
   rule. No new benchmark, framework or production implementation in design.

Source evidence: wyrd-storage/src/handle.rs and cloud.rs; Bifrost storage/mod.rs;
shared wyrd-runtime outbox.rs::reserve; server components/storage/inventory.rs,
scribe_outbox.rs and common wyrd-storage service.rs completion functions.

## Completed standalone File deletion — approved 2026-11-30

Public operation: `DELETE /v1/storage/files/{upload_id}`. Reuse existing UploadId;
resolve its stored object and ownership under the authenticated tenant. Require
an explicitly assigned `storage:delete` grant for authorized administrators;
verifier:run alone does not authorize deletion. Reject Card-owned uploads and
keep their cleanup owned by Card deletion. Do not accept arbitrary storage paths
or add a separate File identity. Coordinate metadata cleanup and physical deletion
at the existing storage owner, preserving safe repeated deletion. Emit inventory
deleted facts only after confirmed physical deletion, through the shared recorder.
Capacity recovery follows visibility and background measurement of those facts.
This is a new surface to implement, not reuse of upload abort or an existing
completed-File deletion endpoint.
