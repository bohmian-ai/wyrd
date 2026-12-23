-- Review draft: complete explicit-histogram Distribution query.
-- Default no-group-by form. $1/$2 range; $3/$4 metric name/unit.
-- $5/$6 two bounds of selected layout; $7 temporality; binder expands layouts.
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
    AND time_unix_nano < $2::timestamptz
    AND metric_name = $3 AND unit = $4 AND metric_type = 'histogram'
    AND aggregation_temporality = $7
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
)
SELECT unit, aggregation_temporality, bounds AS explicit_bounds,
       bucket_index,
       CASE WHEN count(bucket_increase) = count(*)
            THEN sum(bucket_increase) END AS count
FROM increments
-- Layout filtering follows predecessor inspection so transitions stay visible.
WHERE bounds = ARRAY[$5::DOUBLE, $6::DOUBLE]
GROUP BY unit, aggregation_temporality, bounds, bucket_index
ORDER BY aggregation_temporality, bounds, bucket_index;
