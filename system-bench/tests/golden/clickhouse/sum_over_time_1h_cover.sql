CREATE TABLE src_latency (ts DateTime64(3, 'UTC'), value Float64, `job` LowCardinality(String), `$promql_series_identity` String)
  ENGINE = Null;

-- Level 1: the 60 s chain.
CREATE TABLE v1 (`job` LowCardinality(String), `$promql_series_identity` String, window_end_ms Int64,
                 state AggregateFunction(sum, Float64))
  ENGINE = AggregatingMergeTree ORDER BY (window_end_ms, `job`, `$promql_series_identity`);

-- Level 2: the same state over 300 s windows, built from the same source rows.
CREATE TABLE v2 (`job` LowCardinality(String), `$promql_series_identity` String, window_end_ms Int64,
                 state AggregateFunction(sum, Float64))
  ENGINE = AggregatingMergeTree ORDER BY (window_end_ms, `job`, `$promql_series_identity`);

CREATE MATERIALIZED VIEW v1_mv TO v1 AS
  SELECT `job`, `$promql_series_identity`,
         (intDiv(toUnixTimestamp64Milli(ts) - 1, 60000) + 1) * 60000 AS window_end_ms,
         sumState(value) AS state
  FROM src_latency
  GROUP BY `job`, `$promql_series_identity`, window_end_ms;

CREATE MATERIALIZED VIEW v2_mv TO v2 AS
  SELECT `job`, `$promql_series_identity`,
         (intDiv(toUnixTimestamp64Milli(ts) - 1, 300000) + 1) * 300000 AS window_end_ms,
         sumState(value) AS state
  FROM src_latency
  GROUP BY `job`, `$promql_series_identity`, window_end_ms;

-- The cover of (t - 1 h, t]: the whole 300 s windows in it, ending in
-- (ceil((t - 1 h) / 300 s) * 300 s, floor(t / 300 s) * 300 s], then the 60 s
-- windows of the edges left over.
SELECT `job`, sum(value) AS value
FROM (
  SELECT `job`, `$promql_series_identity`, sumMerge(state) AS value
  FROM (
    SELECT * FROM v2
    WHERE window_end_ms > {t:Int64} - 3600000 + positiveModulo(3600000 - {t:Int64}, 300000)
      AND window_end_ms <= {t:Int64} - positiveModulo({t:Int64}, 300000)
    UNION ALL
    SELECT * FROM v1
    WHERE window_end_ms > {t:Int64} - 3600000 AND window_end_ms <= {t:Int64}
      AND NOT (window_end_ms > {t:Int64} - 3600000 + positiveModulo(3600000 - {t:Int64}, 300000)
               AND window_end_ms <= {t:Int64} - positiveModulo({t:Int64}, 300000))
      AND (SELECT throwIf({t:Int64} % 60000 != 0, 'the evaluation time is not a multiple of the window width, 60000 ms')) = 0)
  GROUP BY `job`, `$promql_series_identity`)
GROUP BY `job`;
