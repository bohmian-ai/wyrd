-- Review draft: complete default chart, no group-by selected.
-- $1/$2: visible from/to; $3: bucket interval; $4/$5: metric name/unit.
-- Native SQL/EXPLAIN verification has not run for this statement.
-- Existing binder adds active typed filters and validated WHERE to source rows;
-- existing allowlist selects grouping keys/aggregate for other approved modes.
WITH per_series AS (
  SELECT date_bin($3::interval, time_unix_nano) AS at,
         metric_type, unit, aggregation_temporality, is_monotonic, series_id,
         last_value(coalesce(CAST(int_value AS DOUBLE), double_value)
                    ORDER BY time_unix_nano) AS value,
         last_value(CAST(int_value AS DECIMAL(38, 0))
                    ORDER BY time_unix_nano) AS integer_value
  FROM bifrost.metrics.points
  WHERE time_unix_nano >= $1::timestamptz
    AND time_unix_nano < $2::timestamptz
    AND metric_name = $4 AND unit = $5
    AND metric_type = 'sum' AND aggregation_temporality = 2 AND NOT is_monotonic
  GROUP BY at, metric_type, unit, aggregation_temporality, is_monotonic, series_id
), bucket_values AS (
  SELECT at, metric_type, unit, aggregation_temporality, is_monotonic, sum(value) AS value,
         CASE WHEN count(integer_value) = count(*)
              THEN CAST(sum(integer_value) AS DECIMAL(38, 4))
         END AS exact_value
  FROM per_series
  GROUP BY at, metric_type, unit, aggregation_temporality, is_monotonic
), rendered AS (
  SELECT *, coalesce(CAST(exact_value AS VARCHAR), CAST(value AS VARCHAR)) AS text
  FROM bucket_values
)
SELECT at, metric_type, unit, aggregation_temporality, is_monotonic, value, CAST(exact_value AS VARCHAR) AS exact_value,
       last_value(text) OVER (
         PARTITION BY metric_type, unit, aggregation_temporality, is_monotonic ORDER BY at
         ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING
       ) AS latest,
       first_value(text) OVER (
         PARTITION BY metric_type, unit, aggregation_temporality, is_monotonic
         ORDER BY value DESC NULLS LAST, exact_value DESC NULLS LAST
       ) AS max,
       CASE WHEN count(exact_value) OVER grouped = count(*) OVER grouped
            THEN CAST(avg(exact_value) OVER grouped AS VARCHAR)
            ELSE CAST(avg(value) OVER grouped AS VARCHAR)
       END AS mean
FROM rendered
WINDOW grouped AS (PARTITION BY metric_type, unit, aggregation_temporality, is_monotonic)
ORDER BY at;
