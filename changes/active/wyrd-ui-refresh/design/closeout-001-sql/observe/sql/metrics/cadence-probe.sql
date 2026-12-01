-- Approved counter probe foundation.
-- $1 selected range end; $2 initially 10 minutes, then 1 hour only if unmeasurable.
-- $3/$4 selected metric name/unit. Histogram reuse must select its own type.
SELECT max(samples) AS samples
FROM (
  SELECT series_id, count(*) AS samples
  FROM bifrost.metrics.points
  WHERE time_unix_nano > $1::timestamptz - $2::interval
    AND time_unix_nano <= $1::timestamptz
    AND metric_name = $3 AND unit = $4
    AND metric_type = 'sum' AND aggregation_temporality = 2 AND is_monotonic
  GROUP BY series_id
) AS series_counts;
