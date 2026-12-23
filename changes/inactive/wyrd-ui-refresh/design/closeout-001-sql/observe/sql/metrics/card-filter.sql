-- Proposed auxiliary control query, not yet approved.
-- $1/$2: range. Existing owner adds active typed filters and validated WHERE.
SELECT subject_card_uid AS value, count(*) AS n
FROM bifrost.metrics.points
WHERE time_unix_nano >= $1::timestamptz
  AND time_unix_nano < $2::timestamptz
GROUP BY subject_card_uid
ORDER BY n DESC, value
LIMIT 11;
