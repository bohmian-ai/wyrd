# CLOSE-003 analytics collection contract completion

Status: contract completion agreed by the maintainer 2026-12-01.
This records design approval, not implementation or runtime verification.

The reconciled [analytics SQL owner](../closeout-001-sql/analytics/collections.md)
specifies exact visibility, reference-page, global-count and revision queries,
binding meanings, cursor semantics and data ceilings. It supersedes Y2/Y3 and
their historical one-read estimates.

Reuse the SQL already supplied in [CLOSE-3, Analytics](../closeout-proposal-r2/tasks/CLOSE-3-cards-settings-closeout.md#analytics-repositories-usage-and-performance)
and original CLOSE-14 Y1–Y3. These are existing API collections, with no new
UI screen or dashboard layout change. No production changes or runtime proof.

1. **Analytics revision/reference collections.** Extend existing HTTP, shared
   client, SDK, CLI and MCP collection inputs with `after` and responses with
   `next_cursor`, using the agreed 50/read-51 ceiling. Revisions retain Y2's
   descending revision seek and return only existing summary fields, without
   reading definition JSON. References seek `(a.id, x.target_revision)` in
   ascending order, following the later agreed stable identity order; both
   values are required because one current asset can pin multiple target
   revisions. Preserve the existing current-referrer and archived membership.

   Y3's instruction to filter visibility before LIMIT must become an exact
   predicate, not the existing `visible()` candidate superset. At the existing
   Analytics owner derive tenant-wide analytics read/write/manage authority,
   eligible exact asset IDs and Service-family read/write authority by evaluating
   the existing `holds`/`EffectivePermissions::contains` methods, including all
   ceilings. Candidate IDs/families come from existing grant/restriction scopes;
   only full-family grants qualify, not an exact-version grant without a viewed
   version. The resulting SQL visibility is maintainer OR global analytics
   authority OR permitted asset ID OR permitted associated Service family,
   matching `Analytics::access` with no viewed version. Keep this projection
   local to Analytics, shared by its reference page and hidden-count query,
   rather than adding a generic permission evaluator. Retain the existing
   row-level access check as a security check; do not repair a loose predicate
   with a fetch-more loop or derive continuation from post-filtered rows.
   Use one visible reference-page SELECT and one `count(*)` over unreadable
   reference entries with no cursor predicate. Preserve `hidden` as the existing
   count of entries, including multiple pinned revisions from one referrer,
   rather than silently changing it to distinct assets. Target authorization
   uses the existing exact read: revisions cost at most two data SELECTs and
   references three, including that target read. No history/reference UI added.

For these collections, continuation is scoped to its collection, parent and
filters; changed filters reset it, malformed/mismatched cursors use existing
validation errors, and each request reauthorizes. No cursor database, snapshot
protocol, compatibility endpoint or automatic all-pages loop. Counts/pages
reflect current committed state; pagination does not freeze concurrent edits.
These are coordinated behavioral contract changes, not merely additive JSON
fields. No stored-data migration or new permission is proposed.


Proof: use existing analytics journeys and StatementCapture at two sizes. Cover
multiple pages, mixed permissions and ceilings, multiple pinned target revisions
from one current referrer, the global hidden-entry count and unchanged exact
pins/archive behavior. Native plans must show target/tenant restriction through
existing indexes, evaluating target-local ordering and the exact count as their
actual workloads. Reuse existing validation errors and permission auditing.
