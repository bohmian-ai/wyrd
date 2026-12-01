-- Approved foundation, full searchable form. $1/$2 range, $3 trimmed search.
-- Empty search text matches all names; existing owner adds supported series filters.
SELECT metric_name, metric_type, unit
FROM bifrost.metrics.series
WHERE hour_unix_nano >= date_bin(INTERVAL '1 hour', $1::timestamptz)
  AND hour_unix_nano < $2::timestamptz
  AND strpos(lower(metric_name), lower($3::text)) > 0
GROUP BY metric_name, metric_type, unit
ORDER BY metric_name, metric_type, unit
LIMIT 51;
