---
id: TASK-028
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [BILL-2, AC-6, READ-3]
depends_on: [TASK-026]
---

# Free eligible storage while over quota

Use 026’s capacity and report. Extend `ObjectInventory` and existing File deletion by upload ID. Keep policy edits in 027 and whole-workspace deletion in 032.

**[Focused proof](README.md#focused-checks)** — Focus `server_verification/pg_hosted_files` and the Identity usage view. Use real ownership changes and a delayed authoritative measurement.

## Acceptance

1. **BILL-2, READ-3** — With over 100 items, enforce scope and eligibility before paging. Use one projection and at most one batched ownership lookup per page. Refuse stale, bound, foreign and unauthorized attempts without removing data.

2. **BILL-2** — Confirm eligible deletion above quota. Preserve unknown completion on interruption and pending refresh until measured. Removing 2 GiB from 10 GiB changes capacity to 8 GiB while 30 GiB accepted and the $20 historical estimate remain unchanged.

## Execution evidence

### Outcome

A member whose role names `storage:delete` opens **Manage storage** from Usage, sees the stored Files they can delete beside the Card objects they may read, confirms one exact File, and follows capacity until it is measured again.

- `GET /v1/tenants/{tenantKey}/storage/objects` lists what the caller may see, newest first, 1 to 100 per page. Files need an explicit `storage:delete` grant. Card files and definitions need Card read within its scope. Either suffices, and both decisions are audited.
- `ObjectInventory::stored_objects` decides scope and deletions inside its one inventory statement, before the page is cut. Deletion reuses `DELETE /storage/files/{upload_id}`.
- No migration, table or index is added (STORE-1).

### Acceptance

| Criterion | Evidence |
|---|---|
| 1 · scope and eligibility before paging | `pg_hosted_files::stored_objects_are_scoped_and_eligible_before_they_are_paged`: 121 stored Files among 120 deleted ones, two Cards and another workspace. The first page is full, the same list comes back at page sizes 7 and 100, and each of six callers sees only its own scope |
| 1 · one projection, one ownership lookup | Same case: pages of 1 and 100 each cost one inventory query and one `wyrd.cards` read, for an unscoped and a scoped reader. The executed plan opens only the page's own partition. `wyrd-sql` `object_owners_probe_an_index_and_name_only_the_asked_cards` proves the lookup is one indexed statement over 20,000 Cards |
| 1 · refusals remove nothing | `pg_hosted_files::freeing_a_file_over_quota_lowers_measured_capacity_and_no_history`: a Card-owned upload answers 409, a foreign one and one another admin already deleted 404, and a wildcard admin 403. The listing is identical afterwards |
| 2 · deletion above quota, delayed measurement | Same case: 10 GiB over a 9 GiB `reject` limit. The 2 GiB deletion is accepted while new Files are still refused. Capacity stays 10 GiB until the reconciler measures 8 GiB, then a File is admitted. Last month's 30 GiB accepted, its buckets and its $20 estimate are equal before, between and after |
| 2 · unknown completion and pending refresh | Chromium `cleanup:` and `measured:` cases against the real server. One deletion's reply is dropped after the server answered 204: the row reads "Outcome unknown", and deleting again settles it. "Deleted · capacity refresh pending" stays through a reread and clears only for a measurement later than the listing's `capacity_pending_until`, once capacity reads 8.0 GiB |

### Correction found while proving this

A server-produced File whose inventory record the storage reconciler restored carries no `upload_id`, so its deletion answered 404 while its bytes stayed counted. `ObjectInventory::produced_file` now matches the upload id its path was minted under. The quota journey deletes such a File.

### Round 1 corrections

| Finding | Result |
|---|---|
| READ-3 · unbounded deletion history | **Open, needs a specification decision.** See below |
| BILL-2 · reconciled Card files break the listing | Fixed. The storage reconciler records what it finds without a Card or relative path, on purpose, so the listing now takes both from the object's trusted path, for the owner, the scoped filter and the deleted-Card filter. `pg_hosted_files::a_card_file_the_measurement_restored_is_listed_with_its_card` puts an unrecorded file under a Card, runs the real measurement, and lists it as an unrestricted and as a Card-scoped reader, then not at all once the Card is deleted |
| BILL-2 · pending clears without a measurement | Fixed. A deletion with no measurement yet stays pending. `ManageStorage.dom.test.tsx` covers no measurement, an earlier one and a later one |
| BILL-2 · no owning action | Fixed. A Card item has **Open Card**, which opens the exact version's Card page. The page comes from TASK-013, so `spike/platform-console` (013, 019, 023, 027) is merged here. Covered by the DOM test and followed in the Chromium `measured:` case |
| Focus moves to another File | Fixed. A File's row is keyed by `upload_id`, a Card item's by its Card, path and instant. The DOM test keeps focus on one File while a refresh inserts a row above it |

**Why the deletion read is still open.** An object can be deleted at any time after it is stored, and only its deletion row, in the partition of the day it was deleted, says so. Stopping the deletion read at the page's end would list Files that no longer exist. Every bounded source is ruled out today:

- Upload sessions cannot decide it: `wyrd-design.md` gives server-produced Files none, and says upload state never substitutes for inventory facts.
- Recording a deletion under the completion's day would falsify `recorded_at`, which billing integrates.
- A record of current objects needs a table STORE-1 does not name.

The choices are to authorize that record in STORE-1 and the architecture, or to have READ-3 accept a deletion read from the page's span to the present. The completion read stays pruned to its page's partitions, as the plan assertion proves; nothing asserts the same of deletions.

### Commands

```sh
mise run fmt:check
mise run codegen:check
mise run check:tenant-isolation
mise run ui:check
mise exec -- cargo clippy --locked -p wyrd-spec -p wyrd-sql -p wyrd-server-registry -p wyrd-testing --all-targets -- -D warnings
scripts/postgres/with-test-postgres.sh -- mise run dev:test -- wyrd-sql 'test(object_owners)'
mise run dev:journey -- server_verification 'test(/^pg_hosted_files::/)'
mise run dev:journey -- server_verification 'test(server_produced_files_are_reclaimed)'
mise run dev:journey -- server_registry 'test(explicit_storage_delete)'
mise run dev:journey -- server_transport 'test(/^pg_openapi_contract::/)'
flock /tmp/wyrd-identity-providers.lock env WYRD_UI_FILTER='^(available|cleanup|measured|unavailable): ' mise run test:identity:ui
flock /tmp/wyrd-identity-providers.lock env WYRD_UI_FILTER='^(cleanup|measured): ' mise run test:identity:ui
```

The second browser run repeats the storage cases on the final code. Clippy, codegen, formatting, `ui:check`, the OpenAPI contract and the two new journeys also ran on the final code; the other checks ran before the pending rule gained its clock bound and the listed object became a tagged union. Captures were taken at 1440, 1280, 820 and 390 pixels, light and dark. The finalized design has no picture of this dialog.

For the round 1 corrections, on the merged code:

```sh
mise run fmt:check
mise run codegen:check
mise run ui:check
mise exec -- cargo clippy --locked -p wyrd-server-registry -p wyrd-testing --all-targets -- -D warnings
mise run dev:journey -- server_verification 'test(/^pg_hosted_files::(a_card_file|stored_objects|freeing)/)'
mise run dev:journey -- server_transport 'test(/^pg_openapi_contract::/)'
flock /tmp/wyrd-identity-providers.lock env WYRD_UI_FILTER='^(cleanup|measured): ' mise run test:identity:ui
```

### Limits

- A page reads 31 days of history, so it can be short or empty while older objects remain. The dialog says how far back it has read and offers **Older objects**.
- Each page also reads deletions from its span's start until now, so a deep page reads more deletion history than the first, and the oldest reads all of it. This is the open READ-3 finding above.
- A scoped Card reader's Card UIDs are named in the inventory statement. A grant covering thousands of Cards needs the Card family recorded on inventory rows.
- Gateway captures and RUM source maps count in capacity but are not listed.
- No product path binds an uploaded File to a Card after completion. The ownership refusal is proven with a real Card-owned upload.
- "Refresh pending" clears only at a measurement more than two seconds after the deletion, the most a server's clock may differ from the database's. A deletion within two seconds before a measurement therefore stays pending until the next one.
