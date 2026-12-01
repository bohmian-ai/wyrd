-- Review draft: complete explicit-histogram time-view query.
-- Default (no group-by) selected-layout/temporality example.
-- $1/$2: visible from/to; $3: existing histogram bucket interval.
-- $4: cadence-aware window interval; $5/$6: metric name/unit.
-- $7/$8: two bounds of this selected layout; $9: temporality.
-- The binder expands all retained layout tuples and their actual bound counts.
-- Existing binder expands selected identity tuples/bounds and active filters.
-- Histogram time-view resolution/budget reconciliation and native proof pending.
WITH evaluations AS (
  SELECT unnest(generate_series($1::timestamptz, $2::timestamptz,
                               $3::interval)) AS at
), points AS (
  SELECT series_id, unit, aggregation_temporality,
         time_unix_nano AS t, start_time_unix_nano AS started,
         explicit_bounds AS bounds,
         CAST(bucket_counts AS DECIMAL(38, 0)[]) AS buckets,
         CAST(histogram_count AS DECIMAL(38, 0)) AS n,
         histogram_sum AS s
  FROM bifrost.metrics.points
  WHERE time_unix_nano >= $1::timestamptz - $4::interval
    AND time_unix_nano <= $2::timestamptz
    AND metric_name = $5 AND unit = $6 AND metric_type = 'histogram'
    AND aggregation_temporality = $9
), samples AS (
  SELECT e.at, p.*,
         CASE WHEN aggregation_temporality = 2 THEN e.at - $4::interval
              ELSE e.at END AS window_start,
         CASE WHEN aggregation_temporality = 2 THEN e.at
              ELSE e.at + $3::interval END AS window_end
  FROM points p JOIN evaluations e ON (
    (p.aggregation_temporality = 2
     AND p.t >= e.at - $4::interval AND p.t <= e.at)
    OR
    (p.aggregation_temporality = 1
     AND p.t >= e.at AND p.t < e.at + $3::interval
     AND p.t >= $1::timestamptz AND p.t < $2::timestamptz)
  )
), previous AS (
  SELECT *, lag(t) OVER series AS previous_time,
         lag(started) OVER series AS previous_start,
         lag(bounds) OVER series AS previous_bounds,
         lag(buckets) OVER series AS previous_buckets,
         lag(n) OVER series AS previous_count,
         lag(s) OVER series AS previous_sum,
         min(t) OVER whole_series AS first_time,
         max(t) OVER whole_series AS last_time,
         count(*) OVER whole_series AS sample_count,
         first_value(n) OVER series_full AS first_count
  FROM samples
  WINDOW series AS (PARTITION BY at, series_id ORDER BY t),
         whole_series AS (PARTITION BY at, series_id),
         series_full AS (PARTITION BY at, series_id ORDER BY t
           ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING)
), expanded AS (
  SELECT *, unnest(generate_series(1, CAST(cardinality(buckets) AS BIGINT)))
              AS bucket_index
  FROM previous
), bucket_samples AS (
  SELECT *, array_element(buckets, bucket_index) AS bucket_count,
         array_element(previous_buckets, bucket_index) AS previous_bucket_count
  FROM expanded
), flags AS (
  SELECT *, coalesce(started <> previous_start, FALSE)
              OR coalesce(n < previous_count, FALSE) AS known_reset,
         previous_time IS NOT NULL AND bounds IS DISTINCT FROM previous_bounds
              AS layout_changed,
         bool_or(CASE WHEN bounds IS NOT DISTINCT FROM previous_bounds
                      THEN bucket_count < previous_bucket_count
                      ELSE FALSE END) OVER (
           PARTITION BY at, series_id, t
         ) AS bucket_decreased
  FROM bucket_samples
), increments AS (
  SELECT *, CASE
           WHEN aggregation_temporality = 1 THEN bucket_count
           WHEN previous_time IS NULL OR started = t THEN 0
           WHEN known_reset OR bucket_decreased THEN bucket_count
           WHEN layout_changed THEN NULL
           ELSE bucket_count - previous_bucket_count END AS bucket_increase,
         CASE
           WHEN aggregation_temporality = 1 THEN n
           WHEN previous_time IS NULL OR started = t THEN 0
           WHEN known_reset OR bucket_decreased THEN n
           ELSE n - previous_count END AS count_increase,
         CASE
           WHEN aggregation_temporality = 1 THEN s
           WHEN previous_time IS NULL OR started = t THEN 0.0
           WHEN known_reset OR bucket_decreased THEN s
           ELSE s - previous_sum END AS sum_increase
  FROM flags
), series_totals AS (
  SELECT *, sum(CASE WHEN bucket_index = 1 THEN count_increase ELSE 0 END)
              OVER (PARTITION BY at, series_id) AS total_count_increase,
         (CAST(arrow_cast(last_time, 'Timestamp(Nanosecond, None)') AS BIGINT)
           - CAST(arrow_cast(first_time, 'Timestamp(Nanosecond, None)')
             AS BIGINT)) / 1e9 AS sampled_seconds,
         (CAST(arrow_cast(first_time, 'Timestamp(Nanosecond, None)') AS BIGINT)
           - CAST(arrow_cast(window_start, 'Timestamp(Nanosecond, None)')
             AS BIGINT)) / 1e9 AS to_start,
         (CAST(arrow_cast(window_end, 'Timestamp(Nanosecond, None)') AS BIGINT)
           - CAST(arrow_cast(last_time, 'Timestamp(Nanosecond, None)')
             AS BIGINT)) / 1e9 AS to_end,
         (CAST(arrow_cast(window_end, 'Timestamp(Nanosecond, None)') AS BIGINT)
           - CAST(arrow_cast(window_start, 'Timestamp(Nanosecond, None)')
             AS BIGINT)) / 1e9 AS window_seconds
  FROM increments
), spacing AS (
  SELECT *, sampled_seconds / nullif(sample_count - 1, 0) AS spacing
  FROM series_totals
), extensions AS (
  SELECT *, CASE WHEN to_start < spacing * 1.1 THEN to_start ELSE spacing / 2 END
              AS start_extension,
         CASE WHEN to_end < spacing * 1.1 THEN to_end ELSE spacing / 2 END
              AS end_extension
  FROM spacing
), scaled AS (
  SELECT *, CASE WHEN aggregation_temporality = 1 THEN 1.0
         WHEN sample_count >= 2 AND sampled_seconds > 0 THEN (
           sampled_seconds
           + CASE WHEN total_count_increase > 0 AND first_count >= 0
                  THEN least(start_extension,
                    sampled_seconds * CAST(first_count AS DOUBLE)
                      / CAST(total_count_increase AS DOUBLE))
                  ELSE start_extension END
           + end_extension
         ) / sampled_seconds / window_seconds END AS scale
  FROM extensions
), normalized AS (
  SELECT *, CAST(bucket_increase AS DOUBLE) * scale AS bucket_weight,
         CAST(count_increase AS DOUBLE) * scale AS observation_count,
         sum_increase * scale AS observation_sum,
         CASE WHEN aggregation_temporality = 1
              THEN CAST(count_increase AS DOUBLE) / window_seconds
              ELSE CAST(count_increase AS DOUBLE) * scale END AS observation_rate
  FROM scaled
  -- Keep non-rateable cumulative series as gaps, not zero-valued contributors.
  WHERE scale IS NOT NULL
), grouped_buckets AS (
  SELECT at, unit, aggregation_temporality, bounds, bucket_index,
         CASE WHEN count(bucket_weight) = count(*) THEN sum(bucket_weight)
              END AS bucket_weight,
         CASE WHEN count(observation_sum) = count(*) THEN sum(observation_sum)
              END AS observation_sum,
         sum(observation_count) AS observation_count
  FROM normalized
  WHERE bounds = ARRAY[$7::DOUBLE, $8::DOUBLE]
  GROUP BY at, unit, aggregation_temporality, bounds, bucket_index
), ranks AS (
  SELECT *, bool_and(bucket_weight IS NOT NULL) OVER whole AS complete,
         sum(bucket_weight) OVER whole AS population,
         sum(bucket_weight) OVER prefix AS cumulative_count,
         coalesce(sum(bucket_weight) OVER preceding, 0.0) AS count_before,
         CASE WHEN bucket_index = 1 THEN 0.0
              ELSE array_element(bounds, bucket_index - 1) END AS lower_bound,
         array_element(bounds, bucket_index) AS upper_bound
  FROM grouped_buckets
  WINDOW whole AS (PARTITION BY at, unit, aggregation_temporality, bounds),
         prefix AS (PARTITION BY at, unit, aggregation_temporality, bounds ORDER BY bucket_index
           ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW),
         preceding AS (PARTITION BY at, unit, aggregation_temporality, bounds ORDER BY bucket_index
           ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING)
), candidates AS (
  SELECT r.*, q.q,
         CASE
           WHEN NOT complete OR population <= 0 THEN NULL
           WHEN upper_bound IS NULL THEN
             CASE WHEN cardinality(bounds) > 0 THEN lower_bound END
           WHEN bucket_index = 1 AND upper_bound <= 0 THEN upper_bound
           ELSE lower_bound + (upper_bound - lower_bound)
                * (q.q * population - count_before) / nullif(bucket_weight, 0)
         END AS estimate,
         complete AND population > 0 AND upper_bound IS NULL
           AND cardinality(bounds) > 0 AS is_lower_bound
  FROM ranks r CROSS JOIN (VALUES (0.50), (0.95), (0.99)) AS q(q)
  WHERE (complete AND population > 0
         AND count_before < q.q * population
         AND cumulative_count >= q.q * population)
     OR (bucket_index = 1 AND (NOT complete OR population <= 0))
)
SELECT at, unit, aggregation_temporality,
       bounds AS explicit_bounds,
       max(observation_sum / nullif(observation_count, 0)) AS mean,
       max(estimate) FILTER (WHERE q = 0.50) AS p50,
       max(estimate) FILTER (WHERE q = 0.95) AS p95,
       max(estimate) FILTER (WHERE q = 0.99) AS p99,
       bool_or(is_lower_bound) FILTER (WHERE q = 0.50) AS p50_is_lower_bound,
       bool_or(is_lower_bound) FILTER (WHERE q = 0.95) AS p95_is_lower_bound,
       bool_or(is_lower_bound) FILTER (WHERE q = 0.99) AS p99_is_lower_bound
FROM candidates
GROUP BY at, unit, aggregation_temporality, bounds
ORDER BY at, aggregation_temporality, bounds;
