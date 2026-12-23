-- Candidate: requests/second by Service for one cumulative monotonic metric.
-- $1/$2: visible chart start/end (timestamptz).
-- $3: chart step (interval); choose a positive step giving at most 48 points.
-- $4: rolling rate window (interval, positive whole seconds).
-- $5/$6: metric name/unit; $7/$8: optional environment/Service selection.
-- $9/$10: the two selected Service groups in this concrete example.
-- The renderer emits 1..20 VALUES rows, one bind per retained group.
WITH evaluations AS (
  SELECT unnest(generate_series($1::timestamptz, $2::timestamptz, $3::interval)) AS at
),
selected_services(service_name) AS (
  VALUES ($9::text), ($10::text)
),
points AS (
  SELECT series_id, service_name, time_unix_nano, start_time_unix_nano,
         CAST(int_value AS DECIMAL(38, 0)) AS i,
         coalesce(CAST(int_value AS DOUBLE), double_value) AS v
  FROM bifrost.metrics.points
  WHERE time_unix_nano >= $1::timestamptz - $4::interval
    AND time_unix_nano <= $2::timestamptz
    AND metric_name = $5 AND unit = $6
    AND metric_type = 'sum' AND is_monotonic AND aggregation_temporality = 2
    AND ($7::text IS NULL OR deployment_environment = $7)
    AND ($8::text IS NULL OR service_name = $8)
),
samples AS (
  SELECT e.at, e.at - $4::interval AS window_start,
         p.series_id, p.service_name,
         CAST(arrow_cast(p.time_unix_nano, 'Timestamp(Nanosecond, None)') AS BIGINT) AS t,
         p.start_time_unix_nano AS start, p.i, p.v,
         lag(p.time_unix_nano) OVER series AS previous_t,
         lag(p.start_time_unix_nano) OVER series AS previous_start,
         lag(p.i) OVER series AS previous_i,
         lag(p.v) OVER series AS previous_v
  FROM points p JOIN selected_services selected
    ON p.service_name IS NOT DISTINCT FROM selected.service_name
  JOIN evaluations e
    ON p.time_unix_nano >= e.at - $4::interval AND p.time_unix_nano <= e.at
  WINDOW series AS (PARTITION BY e.at, p.series_id, p.service_name ORDER BY p.time_unix_nano)
),
observed AS (
  SELECT at, window_start, series_id, service_name,
         min(t) AS first_t, max(t) AS last_t, count(*) AS n,
         first_value(v ORDER BY t) AS first_v,
         CASE WHEN count(i) = count(*) THEN CAST(sum(
           CASE WHEN previous_t IS NULL THEN CAST(0 AS DECIMAL(38, 0))
                WHEN start <> previous_start OR i < previous_i THEN i
                ELSE i - previous_i END
         ) AS DOUBLE)
         ELSE sum(
           CASE WHEN previous_t IS NULL THEN 0.0
                WHEN start <> previous_start OR v < previous_v THEN v
                ELSE v - previous_v END
         ) END AS increase
  FROM samples
  GROUP BY at, window_start, series_id, service_name
  HAVING count(*) >= 2 AND max(t) > min(t)
),
intervals AS (
  SELECT *, (last_t - first_t) / 1e9 AS sampled,
         (last_t - first_t) / 1e9 / (n - 1) AS spacing,
         (first_t - CAST(arrow_cast(window_start, 'Timestamp(Nanosecond, None)') AS BIGINT)) / 1e9 AS to_start,
         (CAST(arrow_cast(at, 'Timestamp(Nanosecond, None)') AS BIGINT) - last_t) / 1e9 AS to_end,
         (CAST(arrow_cast(at, 'Timestamp(Nanosecond, None)') AS BIGINT)
           - CAST(arrow_cast(window_start, 'Timestamp(Nanosecond, None)') AS BIGINT)) / 1e9 AS window_seconds
  FROM observed
),
bounds AS (
  SELECT *, CASE WHEN increase > 0 AND first_v >= 0
                 THEN least(to_start, sampled * first_v / increase)
                 ELSE to_start END AS start_distance
  FROM intervals
),
rates AS (
SELECT at, service_name,
       sum(increase * (
         (sampled
           + CASE WHEN start_distance < spacing * 1.1 THEN start_distance ELSE spacing / 2 END
           + CASE WHEN to_end < spacing * 1.1 THEN to_end ELSE spacing / 2 END
         ) / sampled / window_seconds
       )) AS value
FROM bounds
GROUP BY at, service_name
)
SELECT at, 'sum' AS metric_type, $6::text AS unit,
       2 AS aggregation_temporality, TRUE AS is_monotonic,
       service_name, value,
       CAST(last_value(value) OVER (
         PARTITION BY service_name ORDER BY at
         ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING
       ) AS VARCHAR) AS latest,
       CAST(max(value) OVER (PARTITION BY service_name) AS VARCHAR) AS max,
       CAST(avg(value) OVER (PARTITION BY service_name) AS VARCHAR) AS mean
FROM rates
ORDER BY at, service_name
