-- Approved standard cursor-paged drawer behavior; SQL remains a review draft.
-- Replaces current 50-row unpaged preview with read 51/show 50.
-- $1/$2: frozen absolute range. Existing owner adds selected metric/active WHERE.
-- series_id is a cursor key, not an additional visible default column.
-- Native identity/tie/paging behavior must be verified before implementation.
SELECT time_unix_nano, metric_name, metric_type, unit,
       CAST(int_value AS VARCHAR) AS int_value, double_value,
       encode(series_id, 'hex') AS series_id
FROM bifrost.metrics.points
WHERE time_unix_nano >= $1::timestamptz
  AND time_unix_nano < $2::timestamptz
ORDER BY time_unix_nano DESC, encode(series_id, 'hex') ASC
LIMIT 51;
