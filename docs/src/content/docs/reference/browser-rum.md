---
title: Browser RUM
description: Browser collector options, controls and diagnostics, the relay contract, source-map commands, HTTP routes, permissions and errors of Wyrd browser real-user monitoring.
pillar: wyrd
section: Reference
order: 7
---

Browser RUM records what people's browsers did in an application: views, `fetch` and XHR requests, errors, named actions, long tasks and Web Vitals. The browser sends batches to the application's own same-origin relay, and the relay forwards them to Wyrd as the application's Service. The browser never holds a Wyrd credential.

The pieces, in the order a team sets them up:

| Piece | Owner |
| --- | --- |
| RUM application: a name, a Service and its allowed environments | `PUT /v1/tenants/{tenantKey}/rum/applications/{name}` or `Rum.put_application` |
| Collector in the page | `initBrowserRum` from `wyrd-ai/browser` (`pnpm add wyrd-ai`) |
| Relay: a same-origin route in the application's backend | `Rum.ingest` with a credential rooted at the application's Service |
| Debug ids and private source maps from CI | `wyrd rum sourcemaps inject` and `wyrd rum sourcemaps upload` |
| Sessions, errors and performance | **Observe → Browser** in the Wyrd UI, or the HTTP reads below |

## Collector options

`initBrowserRum(options)` starts collecting at once unless `initialState` is `stopped`. It throws a `TypeError` when `endpoint` is not same-origin or `release` or `environment` is empty.

| Option | Default | Meaning |
| --- | --- | --- |
| `endpoint` | required | The relay URL, such as `/rum`; must be same-origin |
| `release` | required | The deployed release; must be an exact version of the application's Service |
| `environment` | required | One of the application's environments |
| `initialState` | `started` | `stopped` waits for `start()`, for applications that decide consent themselves |
| `signals` | all | Any of `view`, `resource`, `error`, `action`, `long_task`, `vital` |
| `sessionSampleRate` | `1` | Fraction of sessions collected, 0 to 1. Every batch reports its rate |
| `session.idleTimeoutMs` | `1800000` | Inactivity that starts a new session |
| `session.maxDurationMs` | `14400000` | Longest one session lasts |
| `session.storage` | `session_storage` | `memory` keeps the session per page instead of per tab |
| `normalizeRoute` | URL path | Names a view; a navigation to the same name is not a new view |
| `normalizeResource` | origin and path | Names a request, or returns `null` to skip it |
| `beforeSend` | none | Returns the event, a redacted copy, or `null` to drop it |
| `traceTargets` | none | Origins, `{ origin, pathPrefix }` objects or regular expressions whose requests receive a W3C `traceparent` |
| `batch.maxEvents` | `100` | Events in one batch |
| `batch.maxBytes` | `65536` | JSON bytes in one batch; a larger single event is dropped |
| `batch.flushIntervalMs` | `5000` | Longest an event waits before its batch is sent |
| `batch.maxQueueEvents` | `1000` | Events queued while a batch is in flight; newer events are dropped |
| `batch.maxRetries` | `5` | Retries of one batch after a 408, 429, 5xx or network failure |
| `batch.retryDelayMs` | `1000` | First retry delay, doubled per retry up to 60 seconds |

The collector never reads DOM text, form values, request or response bodies, headers or cookies, and strips query strings and fragments from default names. A user id is sent only after `setUser`. Vitals are LCP and INP in milliseconds and CLS unitless; each view reports which of them its browser can measure, and a view whose browser cannot measure a vital counts as unknown, not zero.

## Controls and diagnostics

| Call | Effect |
| --- | --- |
| `start()` | Start or resume collection and delivery |
| `stop()` | Stop collection and delivery; queued events stay |
| `clear()` | Drop every queued and retrying event |
| `flush()` | Send queued events now; resolves when the attempt settles |
| `addAction(name, { durationMs })` | Record one named action |
| `addError(error)` | Record one handled error |
| `setUser(id)` | Attach a deliberately chosen user id to later events, or remove it with `null` |
| `diagnostics()` | `state`, `sampled`, `queued`, `in_flight`, `delivered`, `failed_attempts`, `dropped` by reason, `last_failure` |

Drop reasons are `queue_full`, `oversize`, `filtered`, `filter_failed`, `rejected`, `retries_exhausted` and `cleared`. Delivery never blocks the application's own requests or rendering.

## Relay contract

The relay posts the browser's JSON body unchanged to `POST /v1/tenants/{tenantKey}/rum/applications/{name}/batches` and returns the answer's status to the browser. Its credential must be rooted at the application's Service and hold `bifrost_record:write`. Wyrd takes the tenant, Service, environment and release check from that credential and the stored application, never from the batch. A retried batch, or an event already received in another batch, is stored once; the receipt counts `accepted` and `duplicates`. Apply the application's own session and abuse controls in the relay.

## Source maps

| Command | Effect |
| --- | --- |
| `wyrd rum sourcemaps inject DIR` | Gives every `.js` or `.mjs` bundle under `DIR` with a sibling `.map` a debug id derived from its content; rerunning changes nothing. Prints each bundle and its id as JSON |
| `wyrd rum sourcemaps upload DIR --application NAME --release RELEASE [--url-prefix PATH]` | Uploads every `.map` under `DIR` as a private artifact; each minified path is `--url-prefix` (default `/`) joined with the bundle's path under `DIR` |

An error resolves against an artifact with the matching debug id, or the same release and minified path. Wyrd never fetches frame URLs. Mapping status is `resolved`, `unmatched` (a later upload resolves it), `unavailable` (the map was deleted or expired), `pending` or `not_applicable` (no stack). The reported stack is always kept.

### Expiring source maps

Wyrd sets no expiry on source maps. `DELETE /v1/tenants/{tenantKey}/rum/applications/{name}/sources/{artifact_id}` removes one map, its index row and its usage. To expire maps by age, add a lifecycle rule to the `WYRD_STORAGE_URL` bucket. The rule must match only the tenant's RUM prefix, because the same tenant prefix also holds Cards and Bifrost tables. Each map is stored at `<data_tenant_id>/rum/<application_id>/<artifact_id>`.

| Store | Rule |
| --- | --- |
| S3 | Expiration `Days: N` with `Filter.Prefix` set to `<data_tenant_id>/rum/` |
| GCS | `Delete` with `age: N` and `matchesPrefix: ["<data_tenant_id>/rum/"]` |
| Azure | Base blob `delete` after `daysAfterCreationGreaterThan: N` with `prefixMatch: ["<container>/<data_tenant_id>/rum/"]` |

Once a rule removes a map, its errors read with mapping `unavailable` and keep their reported stack. The map is still listed and still counted in usage until you delete it through the route.

## HTTP routes and permissions

| Route | Permission |
| --- | --- |
| `GET /v1/tenants/{tenantKey}/rum/applications` | `cards:read` on the Service family; lists only readable applications |
| `GET`, `PUT`, `DELETE /v1/tenants/{tenantKey}/rum/applications/{name}` | `cards:read` or `cards:write` on the Service family |
| `POST /v1/tenants/{tenantKey}/rum/applications/{name}/batches` | `bifrost_record:write`, rooted at the application's Service |
| `POST /v1/tenants/{tenantKey}/rum/applications/{name}/sources` | `rum_source:write` |
| `GET /v1/tenants/{tenantKey}/rum/applications/{name}/sources` | `rum_source:read` |
| `DELETE /v1/tenants/{tenantKey}/rum/applications/{name}/sources/{artifact_id}` | `rum_source:write` |
| `GET /v1/tenants/{tenantKey}/rum/applications/{name}/sessions`, `/sessions/{session_id}`, `/errors`, `/errors/{event_id}`, `/performance` | `cards:read` on the Service family and `bifrost_query:read` |
| `GET /v1/tenants/{tenantKey}/rum/explorer` | the same, per section: one application's view, an error group's occurrences, and an open session or error in one request |

Reads take `from` and `to` (ingestion time, `to` exclusive). Lists return 50 rows and a `next_cursor`; pass it back as `cursor` with the same application, window and filter to read the next 50, and a cursor from another read is refused with `WYRD_RUM_400_INVALID_REQUEST`. Sessions take `page` to keep only sessions that viewed that exact page, with all their events. Errors group by exact type and message, and their session counts are estimates. Performance reports each view's latest vital sample, ten slowest pages and requests, and the minimum and maximum sampling rate; a failed section is named in `problems` while the others still answer. An error's original frames appear only for a caller with `rum_source:read`; others see its mapping status alone. Events follow tenant table expiration, and source maps follow the bucket lifecycle rule above; RUM adds no default expiry.

## Errors

| Condition | Result |
| --- | --- |
| Malformed application, batch, identity, map or range; release not a version of the Service; environment not allowed | `WYRD_RUM_400_INVALID_REQUEST` naming `details.field` |
| Body that does not match the wire schema | `WYRD_SPEC_400_VALIDATION` |
| Unknown application, event, session or artifact in the tenant | `WYRD_RUM_404_NOT_FOUND` |
| Missing permission | `WYRD_PERMISSION_403_DENIED_RBAC` |
| Relay credential rooted at another Card | `WYRD_VALA_403_BIFROST_CARD_SCOPE` |
| Relay credential with no Service root | `WYRD_AUTH_403_WORKLOAD_CONTEXT_REQUIRED` |
| Ingest not acknowledged in time; the relay retries | `WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE` |
