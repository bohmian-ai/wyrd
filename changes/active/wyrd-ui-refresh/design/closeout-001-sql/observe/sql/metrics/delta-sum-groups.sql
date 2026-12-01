-- Review draft: complete default delta-sum Service/meaning selection.
-- $1/$2: from/to; $3/$4: metric name/unit. Existing owner adds active filters.
WITH series_increase AS (
  SELECT service_name, series_id, is_monotonic,
         CASE WHEN count(int_value) = count(*)
              THEN CAST(sum(CAST(int_value AS DECIMAL(38, 0))) AS DOUBLE)
              ELSE sum(coalesce(CAST(int_value AS DOUBLE), double_value))
         END AS increase
  FROM bifrost.metrics.points
  WHERE time_unix_nano >= $1::timestamptz
    AND time_unix_nano < $2::timestamptz
    AND metric_name = $3 AND unit = $4
    AND metric_type = 'sum' AND aggregation_temporality = 1
  GROUP BY service_name, series_id, is_monotonic
)
SELECT service_name, is_monotonic, sum(increase) AS measure
FROM series_increase
GROUP BY service_name, is_monotonic
ORDER BY measure DESC NULLS LAST, service_name, is_monotonic
LIMIT 21;
