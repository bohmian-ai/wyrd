-- Review draft: complete default delta rate, no group-by selected.
-- $1/$2: from/to; $3: bucket interval; $4/$5: metric name/unit.
-- $6: positive bucket seconds.
-- Native SQL/EXPLAIN verification has not run for this statement.
WITH per_series AS (
  SELECT date_bin($3::interval, time_unix_nano) AS at,
         metric_type, unit, aggregation_temporality, is_monotonic, series_id,
         sum(CAST(int_value AS DECIMAL(38, 0))) AS integer_increase,
         sum(coalesce(CAST(int_value AS DOUBLE), double_value)) AS increase,
         count(int_value) = count(*) AS integer_only
  FROM bifrost.metrics.points
  WHERE time_unix_nano >= $1::timestamptz
    AND time_unix_nano < $2::timestamptz
    AND metric_name = $4 AND unit = $5
    AND metric_type = 'sum' AND aggregation_temporality = 1
  GROUP BY at, metric_type, unit, aggregation_temporality, is_monotonic, series_id
), rates AS (
  SELECT at, metric_type, unit, aggregation_temporality, is_monotonic,
         CASE WHEN bool_and(integer_only)
              THEN CAST(sum(integer_increase) AS DOUBLE)
              ELSE sum(increase)
         END / $6 AS value
  FROM per_series
  GROUP BY at, metric_type, unit, aggregation_temporality, is_monotonic
)
SELECT at, metric_type, unit, aggregation_temporality, is_monotonic, value,
       CAST(last_value(value) OVER (
         PARTITION BY metric_type, unit, aggregation_temporality, is_monotonic ORDER BY at
         ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING
       ) AS VARCHAR) AS latest,
       CAST(max(value) OVER grouped AS VARCHAR) AS max,
       CAST(avg(value) OVER grouped AS VARCHAR) AS mean
FROM rates
WINDOW grouped AS (PARTITION BY metric_type, unit, aggregation_temporality, is_monotonic)
ORDER BY at;
