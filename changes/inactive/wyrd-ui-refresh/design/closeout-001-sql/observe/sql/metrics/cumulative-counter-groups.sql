-- Review draft: complete cumulative-counter group-selection statement.
-- $1/$2: rank-window start/end. Caller resolves start as
-- min(visible_from, visible_to - rate_window), end as visible_to.
-- $3/$4: metric name/unit. Existing binder adds active filters at the source.
-- Native SQL/EXPLAIN verification has not run for this revised statement.
WITH samples AS (
  SELECT series_id, service_name, time_unix_nano AS sample_time,
         CAST(arrow_cast(time_unix_nano,
                         'Timestamp(Nanosecond, None)') AS BIGINT) AS t,
         start_time_unix_nano AS start,
         CAST(int_value AS DECIMAL(38, 0)) AS i,
         coalesce(CAST(int_value AS DOUBLE), double_value) AS v,
         lag(time_unix_nano) OVER series AS previous_time,
         lag(start_time_unix_nano) OVER series AS previous_start,
         lag(CAST(int_value AS DECIMAL(38, 0))) OVER series AS previous_i,
         lag(coalesce(CAST(int_value AS DOUBLE), double_value)) OVER series
           AS previous_v
  FROM bifrost.metrics.points
  WHERE time_unix_nano >= $1::timestamptz
    AND time_unix_nano <= $2::timestamptz
    AND metric_name = $3 AND unit = $4
    AND metric_type = 'sum' AND is_monotonic AND aggregation_temporality = 2
  WINDOW series AS (PARTITION BY series_id ORDER BY time_unix_nano)
), observed AS (
  SELECT series_id, service_name, min(t) AS first_t, max(t) AS last_t, count(*) AS n,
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
  GROUP BY series_id, service_name
  HAVING count(*) >= 2 AND max(t) > min(t)
), intervals AS (
  SELECT *, (last_t - first_t) / 1e9 AS sampled_seconds,
         (last_t - first_t) / 1e9 / (n - 1) AS spacing,
         (first_t - CAST(arrow_cast($1::timestamptz,
           'Timestamp(Nanosecond, None)') AS BIGINT)) / 1e9 AS to_start,
         (CAST(arrow_cast($2::timestamptz,
           'Timestamp(Nanosecond, None)') AS BIGINT) - last_t) / 1e9 AS to_end,
         (CAST(arrow_cast($2::timestamptz, 'Timestamp(Nanosecond, None)') AS BIGINT)
           - CAST(arrow_cast($1::timestamptz, 'Timestamp(Nanosecond, None)')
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
)
SELECT service_name, sum(extrapolated_increase) AS measure
FROM per_series_increase
GROUP BY service_name
ORDER BY measure DESC NULLS LAST, service_name
LIMIT 21;
