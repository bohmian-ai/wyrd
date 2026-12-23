-- Review draft: complete default Service-group selection.
-- $1/$2: from/to; $3/$4: metric name/unit. Add active source filters via owner.
WITH series_mean AS (
  SELECT service_name, series_id,
         avg(coalesce(CAST(int_value AS DOUBLE), double_value)) AS mean_value
  FROM bifrost.metrics.points
  WHERE time_unix_nano >= $1::timestamptz
    AND time_unix_nano < $2::timestamptz
    AND metric_name = $3 AND unit = $4 AND metric_type = 'sum' AND aggregation_temporality = 2 AND NOT is_monotonic
  GROUP BY service_name, series_id
)
SELECT service_name, sum(mean_value) AS measure
FROM series_mean
GROUP BY service_name
ORDER BY measure DESC NULLS LAST, service_name
LIMIT 21;
