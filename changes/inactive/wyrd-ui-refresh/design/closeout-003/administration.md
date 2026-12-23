# CLOSE-003 administration contract completion

Status: contract completion agreed by the maintainer 2026-12-01.
This records design approval, not implementation or runtime verification.

The reconciled [administration SQL owner](../closeout-001-sql/settings/administration.md)
specifies the exact compositions and supersedes the corresponding historical
sketches. It preserves the existing directory request limit and fields.

Reuse the SQL already supplied in [CLOSE-3, Settings and principals](../closeout-proposal-r2/tasks/CLOSE-3-cards-settings-closeout.md#rum-settings-and-principals)
and the original CLOSE-13 J5–J9. These are the consumer/contract corrections,
not replacement page design. No production changes or runtime proof.

1. **Roles and Settings composition.** Extend GET `/v1/access/roles` with
   `after`, literal case-insensitive name-prefix search `q`, and exact-name
   selection `name` (exclusive of search/continuation). Return existing `roles`
   plus nullable `next_cursor`; each page is 50 roles, read 51. Keep the draft's
   two reads: definitions first, then distinct eligible holder counts for the
   displayed IDs; an exact-name selection uses the same owner for one role.
   Zero means a successful count with no holders, never a failed count read.
   This supports existing edit/delete links outside the current page without
   a new exact-resource API. Keep PUT/DELETE behavior and built-in protections.
   PUT's returned Role uses an exact lookup and count, not a tenant-wide scan.
   Update existing Rust/Python/TypeScript role-list methods, CLI and MCP inputs
   and responses together. They expose continuation without fetching every page.

   Reuse the approved compact-count salvage: GET `/v1/access/counts`, HTTP/UI
   only, returning People and Service-account active/suspended counts and the
   Role total through the draft's two plain scalar statements. Replace the
   layout's two directory requests and full Role list with that one request.
   The existing three shell counts keep their meaning. Stop providing an
   exhaustive `roleNames` array from the layout. Roles loads its own page;
   People invitations, AccountDrawer/GrantFields and Gateway Controls load
   searchable Role pages only when needed, retain the selected name/value,
   reset continuation on search changes and surface loading/refusal locally.
   No role picker may silently treat its first page as all roles. Preserve
   existing intentional defaults such as the invitation's `viewer` selection
   through exact-name loading when it is absent from the page.

2. **Selected account access.** Extend existing GET
   `/v1/principals/{id}/access` with `after`; its `AccessSummary.grants` becomes
   an explicit 50-grant page with `next_cursor`. Its combined `permissions`
   remains the complete union of that account's binding contributions, independent
   of the page. Preserve account kind/status/restriction and direct/provider/
   Group provenance; do not redefine this as a credential-specific authority
   check or add implicit permissions absent from the existing summary.
   Reuse J7's account-targeted binding predicate (direct bindings plus membership
   in the account's Groups), adding `b.source` and `r.permissions` to its
   projection so the existing grant decoder has all its inputs.
   Read exact account metadata without directory enrichment, distinct contributing
   `(scope, role operations)` bundles using the same targeted predicate, and
   the ordered 51-row grant page: three plain data SELECTs, no tenant-wide
   bindings/groups load and no per-grant lookup. Compile bundles through existing
   `compile_binding`, preserving existing deduplication semantics. The complete
   permission union necessarily covers all contributing scopes; it is not capped
   to 50. This replaces the historical draft's incomplete two-read drawer ceiling
   with three, explicitly keeping complete permissions beside paged provenance.
   Existing credential reads stay separate and independently authorized.
   Update existing access-summary SDK/CLI/MCP callers with `after` and
   `next_cursor`; the drawer offers continuation, and successful grant/revoke
   reloads the summary and first grant page. No new access endpoint or resolver.

For these collections, continuation is scoped to its collection, parent and
filters; changed filters reset it, malformed/mismatched cursors use existing
validation errors, and each request reauthorizes. No cursor database, snapshot
protocol, compatibility endpoint or automatic all-pages loop. Counts/pages
reflect current committed state; pagination does not freeze concurrent edits.
These are coordinated behavioral contract changes, not merely additive JSON
fields. No stored-data migration or new permission is proposed.

### Retained assigned outcomes and proof

Keep J6's existing kind/name/email/Role filters, workload restrictions and full
filtered-population status counts. Its current 100-row directory paging stays;
the historical generic LIMIT 51 does not override it. Use a base page, batched
assignments for displayed IDs, status counts and first-issuer labels for displayed
Users: at most four data SELECTs, with no correlated per-principal reads.
Keep J8 compact counts, J9 redacted bounded issuer/Secrets lists and the assigned
redacted Operator/platform directory salvage in CLOSE-003. These outcomes were
present in the packet and remain required; do not finish the frozen PRINCIPALS
merge or add machine surfaces for the HTTP/UI-only optimization reads.

Count full HTTP/data/control statements and sequential waves, not only the
replaced SELECT. Shell counts are one HTTP/two data reads; Roles or an active
Role picker one HTTP/two data reads; selected account one HTTP/three data reads
plus its independent credential request. Role counts depend on the returned
definitions, while account identity validation precedes its two targeted reads.
Principal enrichment depends on the bounded directory page; counts do not.
No Bifrost reads
are introduced by these administration/metadata changes. Preserve inherited
SvelteKit navigation hover preloading without eager per-row detail loads.

Reuse existing journeys for beyond-first-page role selection/editing, complete
permissions across grant pages, direct/inherited/provider sources, failed count
reads and credential/redacted-directory denial.
StatementCapture at two sizes must prove fixed reads. Native plans must show
tenant/role/account restriction through existing indexes; aggregates are assessed
as their actual workloads,
not forced into packed SQL to meet an obsolete one-read sketch. No new index
or EXPLAIN success is claimed by this source inspection.

