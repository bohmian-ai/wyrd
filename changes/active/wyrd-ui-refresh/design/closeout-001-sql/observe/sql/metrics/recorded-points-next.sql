-- Review draft for approved drawer paging; no OFFSET or count query.
-- $1/$2: unchanged absolute range; $3/$4: last DISPLAYED timestamp/series ID.
-- Existing binder appends active source predicates and remaps cursor binds.
SELECT time_unix_nano, metric_name, metric_type, unit,
       CAST(int_value AS VARCHAR) AS int_value, double_value,
       encode(series_id, 'hex') AS series_id
FROM bifrost.metrics.points
WHERE time_unix_nano >= $1::timestamptz
  AND time_unix_nano < $2::timestamptz
  AND (time_unix_nano < $3::timestamptz
       OR (time_unix_nano = $3::timestamptz
           AND encode(series_id, 'hex') > $4))
ORDER BY time_unix_nano DESC, encode(series_id, 'hex') ASC
LIMIT 51;
