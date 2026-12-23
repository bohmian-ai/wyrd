-- Approved foundation, full two-ID example.
-- $1/$2 range; $3 metric name; $4/$5 retained series IDs (at most 20 total).
SELECT encode(series_id, 'hex') AS series,
       last_value(to_json(resource_attributes) ORDER BY hour_unix_nano) AS resource,
       last_value(scope_name ORDER BY hour_unix_nano) AS scope_name,
       last_value(scope_version ORDER BY hour_unix_nano) AS scope_version,
       last_value(to_json(scope_attributes) ORDER BY hour_unix_nano) AS scope,
       last_value(to_json(attributes) ORDER BY hour_unix_nano) AS attributes
FROM bifrost.metrics.series
WHERE hour_unix_nano >= date_bin(INTERVAL '1 hour', $1::timestamptz)
  AND hour_unix_nano < $2::timestamptz
  AND metric_name = $3
  AND series_id IN (decode($4, 'hex'), decode($5, 'hex'))
GROUP BY series_id;
