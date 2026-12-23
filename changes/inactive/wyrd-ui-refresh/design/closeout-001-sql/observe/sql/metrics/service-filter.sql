-- Proposed auxiliary control query, not yet approved.
-- $1/$2: range. Existing owner adds active typed filters and validated WHERE.
SELECT service_name AS value, count(*) AS n
FROM bifrost.metrics.points
WHERE time_unix_nano >= $1::timestamptz
  AND time_unix_nano < $2::timestamptz
GROUP BY service_name
ORDER BY n DESC, value
LIMIT 11;
