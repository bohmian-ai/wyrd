# Metrics

Settled direction: follow the agreed OpenObserve approach. Concrete SQL approval is preserved below; migration does not reopen decisions or approve sketches.

SQL notation inherited from the research: `F` means the same resolved time
range, typed filters and validated WHERE expression before pagination. Angle
brackets are unresolved sketch placeholders, not executable or approved SQL.
An implementor must not fill these gaps with an invented query.


The old four sketches are withdrawn as implementation-ready SQL. Before this
step starts, approve the actual query for every retained chart and its output
contract. Do not remove the exact integer path, Latest/Max/Mean, histogram
mean/rate/distribution, aggregation controls or apart mode merely because one
mock omits them. Preserve existing supported metric kinds or explicitly agree
which behavior is removed. This includes exponential histograms and summaries
where the current owner supports them; an explicit-bucket sketch is not a
complete replacement.

Use existing metricBinds and identity definitions. Keep metric name, type,
unit, temporality and monotonicity distinct; metric name alone is insufficient
to choose a query shape. Preserve group-by keys and apart-by-series behavior.
Every returned chart must still have the identities its consumers require.

**M1 — concrete OpenObserve-style rolling-rate proposal:**

The maintainer agreed reset-aware counter differences, then requested the
concrete OpenObserve-style query and comparison before implementation.
[Counter implementation handoff](../../observe-counter-rate.md) now supplies the
exact [group-selection SQL](../../observe-counter-rate-groups.sql),
[chart SQL](../../observe-counter-rate.sql), binds, time bounds, window rule, modes,
outputs, statement budgets and executable reference comparison. It supersedes
the prior ending-bucket/no-lookback recommendation for cumulative sums.

Use a rolling window at each chart evaluation, adjust resets per series,
extrapolate edges as OpenObserve does and aggregate series rates afterwards.
Preserve recorded-start reset detection and integer differences; the handoff
identifies those two deliberate differences from OpenObserve's floating sample
interface. Read exactly one rate window before visible start; fewer than two
distinct sample times produce no rate, not zero.

The native proof passes 63 case/evaluation checks: 61 match the actual pinned
OpenObserve function and two preserve the stated Wyrd behavior. It also checks
50 groups at two point counts, complete top-20 timelines and retained server
legend summaries. This is concrete design evidence, not production integration
or approval of the rest of the metric queries. Implementation follows approval
of this handoff, without another rate-design phase.

For gauges and non-monotonic cumulative sums, preserve the current per-series
last value per bucket, followed by the existing cross-series aggregation
(sum for sums, mean for gauges unless the user selects another aggregation).
For delta sums, add deltas per bucket before the rate conversion. Averaging
all raw points across series is not an equivalent replacement.

**Explicit histogram correction — proposed algorithm, SQL still to approve:**

- Keep every bucket count, including overflow. Counts in OTLP explicit
  histograms are per bucket, not cumulative across bucket indices.
- For cumulative points, first derive per-series per-bucket increases with
  recorded-start/reset handling. Changes of bounds must not subtract unrelated
  bucket indices. Merge only compatible layouts, or align them explicitly;
  do not silently combine different bounds as identical buckets.
- Compute the quantile rank using the total count including overflow; locate
  that rank using cumulative bucket weights and interpolate inside the finite
  bucket. A weighted percentile of upper-bound values is not this operation.
- Proposed conventional overflow behavior: if the requested rank is in the
  +Inf bucket, return the last finite bound; with no finite bound return no
  estimate. Zero total count also returns no estimate. Surface the estimate
  as bucket-based, rather than implying raw-sample precision.
- Example: bounds [10], counts [5,95] must retain a population of 100. Removing
  the 95 overflow observations before computing p95 is forbidden.

UNNEST may be needed to expose buckets. Its verified positional behavior is
an execution detail, not proof of correct reset, merge or percentile logic.
The required windows/nesting must be presented with that observable purpose
before implementation; no server function or browser calculation replaces it.

**Group bound and labels — proposed, not approved:**

Retain the current top-20 ranking meaning (total rate or mean gauge over the
range), rather than changing it to alphabetical selection. A separate group
selection query returns at most 21 identities; retain 20 and use the extra
identity only to signal more. Chart reads then restrict to those 20 and return
their complete bucket timelines. Group selection may itself be expensive;
its LIMIT does not bound aggregation work. Reuse the same per-series/bucket
calculation where needed; no copied competing implementation.

In apart mode the selected identities already bound series IDs to 20, so the
existing seriesLabelsQuery can resolve those IDs in one read. In grouped mode,
use the returned group columns for labels; do not collect every contributing
series ID to feed an allegedly bounded label lookup. If a retained consumer
needs additional labels, specify that requirement before implementing.

**Budget to finalize with approved chart inventory:** one page metric-name
read; per selected metric, one group-selection read + C retained chart reads
+ one labels read only when apart mode needs it. C must be fixed by the page's
approved visible charts, not grow with data rows. Wave 1 loads names and group
selection; wave 2 loads restricted charts and any apart labels. If names must
first determine the selected metric/meaning, record that additional dependency
wave rather than claiming two. Preserve existing auxiliary reads until their
callers are explicitly replaced and their final budget is accounted for.

The cumulative-counter substep now has a concrete implementation handoff.
Other metric shapes still require their concrete query approval; the counter
proof does not approve histogram, gauge or delta replacements. Implement the
approved counter substep without waiting for unrelated metric redesigns.


## Readiness

This page preserves the existing decisions and remaining SQL work. Where only
a query shape or algorithm is recorded, the concrete statement still needs to
be recorded and agreed here before implementation. The OpenObserve direction
is settled; completing SQL detail does not authorize redesigning the page.
