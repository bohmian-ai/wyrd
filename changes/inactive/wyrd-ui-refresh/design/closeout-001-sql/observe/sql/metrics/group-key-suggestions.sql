-- Proposed retention of existing bounded key discovery, not yet approved.
-- $1/$2: range; $3: metric name; existing owner adds supported series filters.
-- These are suggestions from at most 100 rows, not an exhaustive key catalog.
SELECT to_json(attributes) AS attributes,
       to_json(resource_attributes) AS resource,
       to_json(scope_attributes) AS scope
FROM bifrost.metrics.series
WHERE hour_unix_nano >= date_bin(INTERVAL '1 hour', $1::timestamptz)
  AND hour_unix_nano < $2::timestamptz
  AND metric_name = $3
LIMIT 100;
