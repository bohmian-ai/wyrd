# Focused concurrency validation

Result: CONFIRMED — FIND-TASK-006-10, REGRESSION.

Subject: candidate 27c03e72c44d4c2c993ef80c79be7dc8352d5adf; original base
1472212fb521b9ac645996e34f8772d2721c8af9; remediation comparison
d5bb1b09e8b74f15b00c51a439487c638a3e88ea to candidate. This check covers only
the newly proposed Performance load serialization regression. Source and tests
were not modified. No runtime latency measurement is claimed.

## Authority and supported scenario

The implementation plan's “Maintainer hard rules — 2026-11-25”, rule 2,
requires independent reads to run concurrently. REQ-020 and REQ-024 retain
independent metrics and trace sources; REQ-024 requires metrics-only periodic
refresh and explicit trace refresh. The revised review workflow assesses the
resulting behavior, without imposing historical test order.

An authorized platform administrator opens Memory, Verification, Bifrost, or
Gateway with both sources available, or changes section/range so the layout
reloads. The metrics batch needs the status, selected section/range, and replica;
it does not consume the trace search result. The trace search likewise does
not consume metrics. Both should start after status without waiting for each
other's terminal response.

## Independently traced source

- `crates/wyrd/wyrd-server/wyrd-ui/src/routes/platform/ui/performance/+layout.server.ts:22`
  reads status. Lines 31–37 then await trace search and response decoding.
  The layout returns status, section, and range only at line 38.
- `crates/wyrd/wyrd-server/wyrd-ui/src/routes/platform/ui/performance/+page.server.ts:22`
  awaits `parent()` before reading status or issuing the metrics POST at
  lines 29–39. Parallel invocation of the load functions cannot remove this
  explicit completion dependency.
- `crates/wyrd/wyrd-server/wyrd-ui/src/lib/performance.ts:176` selects a trace
  search for each non-Overview section. Overview skips it.
- The remediation diff replaces the prior page loader's `Promise.all` over
  metrics and trace reads with the parent dependency above. This is a
  fix-induced serialization, rather than an unchanged area reopened without cause.
- `crates/wyrd/wyrd-server/src/components/platform/telemetry/traces.rs:54`
  sets the trace read deadline to five seconds; lines 420–422 enforce it.
  A slow trace read can therefore withhold the start of otherwise independent
  metrics for that interval. The page now pays trace time plus metrics time,
  instead of their overlapping duration. This is a supported ordinary page load
  and an explicit mandatory query-audit violation, not speculative hardening.
- `crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.test.ts:2199` runs the
  layout to completion before calling the page loader. The query-count test
  at line 2204 covers all five sections and both replica modes, but line 2227
  explicitly expects only one read in flight. That assertion preserves the
  regression rather than protecting the required concurrency.

The first query-audit totals remain bounded: a non-Overview opening or
section/range reload makes one status call, one trace search, and one metrics
batch. That trace search is the one Bifrost read; metrics use the configured
metrics backend. Overview makes status plus one metrics batch and zero trace
reads. A periodic `platform:performance` invalidation reruns only the page:
one metrics batch and zero trace reads. Keeping those counts and refresh
semantics does not require serializing independent reads on explicit navigation.

## Smallest testable correction

Remove the trace-completion dependency from metrics startup within the existing
Performance load owners. Preserve status-first authorization/configuration
handling, one metrics batch, one trace search for an explicit section/range
load, no trace search on periodic metric invalidation, cancellation signals,
and independent error rendering. No durable state, protocol, dependency, or
generic coordination framework is justified.

Extend the existing load/count regression proof with a deterministic held
trace response: after status succeeds, the metrics request must start before
that trace response is released, and both requests must still occur exactly
once. Preserve the existing repeated metric-refresh assertion. The existing
UI runner is sufficient for this load scheduling seam; the production browser
journey remains the connected feature proof. Do not prescribe artificial
timing sleeps or historical RED execution.
