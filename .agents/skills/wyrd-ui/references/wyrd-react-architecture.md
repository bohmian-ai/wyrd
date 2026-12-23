# React application ownership

Rust serves an embedded Vite SPA. TanStack Router owns validated URLs,
navigation, route code splitting and browser history. Keep shareable filters,
selection and paging in the URL. Use Router context for the session client.
Route loading and mounted views share Query options and normalized keys.
Let Query decide freshness, including on intent preload. Do not maintain
another result store in Router or component effects.

[External loading](https://tanstack.com/router/latest/docs/framework/react/guide/external-data-loading)
and [parallel reads](https://tanstack.com/query/latest/docs/framework/react/guides/request-waterfalls)
guide route composition. Load the route module alongside one session read.
Start independent authorized reads together. Avoid serial child fetches,
per-row lookups, hidden panel reads and wide invalidation. Pass Query's
[AbortSignal](https://tanstack.com/query/latest/docs/framework/react/guides/query-cancellation)
through fetch. Verify release at the server. Honor active polling separately
from cache freshness. Virtualize span rows and keep graph interaction local.

Use a session-owned QueryClient with tenant, viewer, operation and normalized
inputs in each key. On identity change hide prior results, cancel reads,
discard the cache and clear Recent. Reconcile other tabs before restoring
protected content. Refusal of one resource leaves the session intact.
Use same-origin typed HTTP. Rust selects the cookie and enforces Origin,
live grants and expiry. Keep secrets out of URLs, storage and diagnostics.
Mutations require confirmation before targeted invalidation. Never replay
an uncertain write. Read back its authoritative state where supported.

Follow RT-4 for freshness, retention and retry rules. Keep session identity
in the client lifetime. Manual refresh, visible progress and Live still
reach the server while fresh. Coalesce overlaps and stop inactive polls.
Do not use focus or reconnect probes for silent permission changes.
