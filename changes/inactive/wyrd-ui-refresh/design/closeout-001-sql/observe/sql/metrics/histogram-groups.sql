-- Review draft: complete explicit-histogram group-selection query.
-- $1/$2: rank-window from/to; $3/$4: metric name/unit; $5: temporality.
-- For cumulative data caller uses at least the approved rate-window duration.
-- Source covers all candidate Services/layouts; existing binder adds filters.
-- Existing binder expands selected identity tuples/bounds and active filters.
-- Native SQL/EXPLAIN verification has not run for this revised statement.
WITH points AS (
  SELECT series_id, unit, aggregation_temporality,
         time_unix_nano AS t, start_time_unix_nano AS started,
         explicit_bounds AS bounds,
         CAST(bucket_counts AS DECIMAL(38, 0)[]) AS buckets,
         CAST(histogram_count AS DECIMAL(38, 0)) AS n,
         histogram_sum AS s
  FROM bifrost.metrics.points
  WHERE time_unix_nano >= $1::timestamptz
    AND ((aggregation_temporality = 1 AND time_unix_nano < $2::timestamptz)
         OR (aggregation_temporality = 2 AND time_unix_nano <= $2::timestamptz))
    AND metric_name = $3 AND unit = $4 AND metric_type = 'histogram'
    AND aggregation_temporality = $5
), previous AS (
  SELECT *, lag(t) OVER series AS previous_time,
         lag(started) OVER series AS previous_start,
         lag(bounds) OVER series AS previous_bounds,
         lag(buckets) OVER series AS previous_buckets,
         lag(n) OVER series AS previous_count,
         lag(s) OVER series AS previous_sum
  FROM points
  WINDOW series AS (PARTITION BY series_id ORDER BY t)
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
           PARTITION BY series_id, t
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
), observed AS (
  SELECT series_id, unit, aggregation_temporality, bounds,
         count_increase,
         min(CAST(arrow_cast(t, 'Timestamp(Nanosecond, None)') AS BIGINT))
           OVER whole AS first_t,
         max(CAST(arrow_cast(t, 'Timestamp(Nanosecond, None)') AS BIGINT))
           OVER whole AS last_t,
         count(*) OVER whole AS n,
         first_value(CAST(n AS DOUBLE)) OVER ordered AS first_v,
         sum(count_increase) OVER whole AS increase
  FROM increments
  WHERE bucket_index = 1
  WINDOW whole AS (PARTITION BY series_id),
         ordered AS (PARTITION BY series_id ORDER BY t
           ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING)
), intervals AS (
  SELECT *, (last_t - first_t) / 1e9 AS sampled_seconds,
         (last_t - first_t) / 1e9 / nullif(n - 1, 0) AS spacing,
         (first_t - CAST(arrow_cast($1::timestamptz,
           'Timestamp(Nanosecond, None)') AS BIGINT)) / 1e9 AS to_start,
         (CAST(arrow_cast($2::timestamptz,
           'Timestamp(Nanosecond, None)') AS BIGINT) - last_t) / 1e9 AS to_end
  FROM observed
), extensions AS (
  SELECT *, CASE WHEN to_start < spacing * 1.1 THEN to_start ELSE spacing / 2 END
              AS start_extension,
         CASE WHEN to_end < spacing * 1.1 THEN to_end ELSE spacing / 2 END
              AS end_extension
  FROM intervals
), contributions AS (
  SELECT *, CASE WHEN aggregation_temporality = 1
                THEN CAST(count_increase AS DOUBLE)
         WHEN n >= 2 AND sampled_seconds > 0 THEN
           CAST(count_increase AS DOUBLE) * (
             sampled_seconds
             + CASE WHEN increase > 0 AND first_v >= 0
                    THEN least(start_extension,
                               sampled_seconds * first_v / CAST(increase AS DOUBLE))
                    ELSE start_extension END
             + end_extension
           ) / sampled_seconds END AS observation_increase
  FROM extensions
)
SELECT unit, aggregation_temporality, bounds AS explicit_bounds,
       sum(observation_increase) AS measure
FROM contributions
WHERE aggregation_temporality = 1 OR (n >= 2 AND sampled_seconds > 0)
GROUP BY unit, aggregation_temporality, bounds
ORDER BY measure DESC NULLS LAST, aggregation_temporality, bounds
LIMIT 21;
