-- Review draft: complete default cumulative-counter chart, no group-by.
-- $1/$2: visible from/to; $3: aligned step; $4: measured rate-window interval.
-- $5/$6: metric name/unit.
-- At most 301 evaluations for the default curve. Existing binder supplies active filters.
-- Native SQL/EXPLAIN verification has not run for this revised statement.
WITH evaluations AS (
  SELECT unnest(generate_series($1::timestamptz, $2::timestamptz,
                               $3::interval)) AS at
), points AS (
  SELECT series_id, time_unix_nano, start_time_unix_nano,
         CAST(int_value AS DECIMAL(38, 0)) AS i,
         coalesce(CAST(int_value AS DOUBLE), double_value) AS v
  FROM bifrost.metrics.points
  WHERE time_unix_nano >= $1::timestamptz - $4::interval
    AND time_unix_nano <= $2::timestamptz
    AND metric_name = $5 AND unit = $6
    AND metric_type = 'sum' AND is_monotonic AND aggregation_temporality = 2
), samples AS (
  SELECT e.at, e.at - $4::interval AS window_start,
         p.series_id, p.time_unix_nano AS sample_time,
         CAST(arrow_cast(p.time_unix_nano,
                         'Timestamp(Nanosecond, None)') AS BIGINT) AS t,
         p.start_time_unix_nano AS start, p.i, p.v,
         lag(p.time_unix_nano) OVER series AS previous_time,
         lag(p.start_time_unix_nano) OVER series AS previous_start,
         lag(p.i) OVER series AS previous_i,
         lag(p.v) OVER series AS previous_v
  FROM points p JOIN evaluations e
    ON p.time_unix_nano >= e.at - $4::interval AND p.time_unix_nano <= e.at
  WINDOW series AS (PARTITION BY e.at, p.series_id ORDER BY p.time_unix_nano)
), observed AS (
  SELECT at, window_start, series_id, min(t) AS first_t, max(t) AS last_t, count(*) AS n,
         first_value(v ORDER BY t) AS first_v,
         CASE WHEN count(i) = count(*) THEN CAST(sum(
           CASE WHEN previous_time IS NULL OR start = sample_time
                  THEN CAST(0 AS DECIMAL(38, 0))
                WHEN start <> previous_start OR i < previous_i THEN i
                ELSE i - previous_i END
         ) AS DOUBLE)
         ELSE sum(
           CASE WHEN previous_time IS NULL OR start = sample_time THEN 0.0
                WHEN start <> previous_start OR v < previous_v THEN v
                ELSE v - previous_v END
         ) END AS increase
  FROM samples
  GROUP BY at, window_start, series_id
  HAVING count(*) >= 2 AND max(t) > min(t)
), intervals AS (
  SELECT *, (last_t - first_t) / 1e9 AS sampled_seconds,
         (last_t - first_t) / 1e9 / (n - 1) AS spacing,
         (first_t - CAST(arrow_cast(window_start,
           'Timestamp(Nanosecond, None)') AS BIGINT)) / 1e9 AS to_start,
         (CAST(arrow_cast(at,
           'Timestamp(Nanosecond, None)') AS BIGINT) - last_t) / 1e9 AS to_end,
         (CAST(arrow_cast(at, 'Timestamp(Nanosecond, None)') AS BIGINT)
           - CAST(arrow_cast(window_start, 'Timestamp(Nanosecond, None)')
             AS BIGINT)) / 1e9 AS window_seconds
  FROM observed
), extensions AS (
  SELECT *, CASE WHEN to_start < spacing * 1.1 THEN to_start ELSE spacing / 2 END
              AS start_extension,
         CASE WHEN to_end < spacing * 1.1 THEN to_end ELSE spacing / 2 END
              AS end_extension
  FROM intervals
), per_series_increase AS (
  SELECT *, increase * (
      sampled_seconds
      + CASE WHEN increase > 0 AND first_v >= 0
             THEN least(start_extension, sampled_seconds * first_v / increase)
             ELSE start_extension END
      + end_extension
    ) / sampled_seconds AS extrapolated_increase
  FROM extensions
), rates AS (
  SELECT at, sum(extrapolated_increase / window_seconds) AS value
  FROM per_series_increase
  GROUP BY at
)
SELECT at, 'sum' AS metric_type, $6::text AS unit,
       2 AS aggregation_temporality, TRUE AS is_monotonic, value,
       CAST(last_value(value) OVER (
         ORDER BY at
         ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING
       ) AS VARCHAR) AS latest,
       CAST(max(value) OVER grouped AS VARCHAR) AS max,
       CAST(avg(value) OVER grouped AS VARCHAR) AS mean
FROM rates
WINDOW grouped AS ()
ORDER BY at;
