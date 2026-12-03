# InfluxDB 3 as a periodic-query system

`approxbench benchmark-external run --engine influxdb3` runs the periodic suites (`suites/showcase-1m`, `suites/showcase-1h`) on an InfluxDB 3 Core server, used the way an InfluxDB user would run those queries.
The adapter is [influxdb3_server](../system-bench/src/engines_external/influxdb3_server.rs); its PromQL-to-SQL rules are in [influxdb3_query](../system-bench/src/engines_external/influxdb3_query.rs).

## Version

InfluxDB 3 Core 3.12.3 (revision 51f4ac865b, DataFusion 52.5), image `influxdb@sha256:f8cd424eff20b584ce41b1ee72959261c4d1b700d2a97c0d21ff1b173b9b1b81` (`influxdb:3.12.3-core`), pinned in `scripts/extbench-up-influxdb3.sh`.

Core is the free single-node server. Enterprise needs a license key and adds compaction and clustering, which these queries do not use.
Core holds at most 5 databases, so the engine holds one install at a time: each repetition of a cell writes all the data again into a fresh database, which is deleted before the next.

## Data

One table per metric, one tag per label (`__name__` is the table), one float field `value`.
Samples are written as line protocol with millisecond timestamps to `/api/v3/write_lp`.
A write returns after the server's write-ahead log flush (every 1 s by default), so the rows can be queried when the ingest step ends.
Queries are SQL sent to `/api/v3/query_sql`, answered as CSV.

## Variants

`scripts/influxdb3-variants.sh <run-directory>` adds three variants to a run directory.
They have no plan files, and run only when `--variant` names them:

| Variant | How each query runs | Exact |
|---|---|---|
| `influxdb3.native` | SQL over the raw rows at query time | yes |
| `influxdb3.downsampled` | the processing engine writes a downsampled table per query at ingest, and the query reads it; a quantile runs as in native | yes |
| `influxdb3.approximate` | quantiles with `approx_percentile_cont` (t-digest, 100 centroids) at query time; the other queries run as in native | quantiles no (recorded as substitutions) |

A downsampled or approximate cell in which every query would run as in native is refused (`NotRun`), since it would repeat the native cell:

| Workload | native | downsampled | approximate |
|---|---|---|---|
| sum_over_time, count, max, sum_rate | runs | runs | refused: no approximate function |
| quantile, quantile_rank, avg_quantile | runs | refused: no exact downsample | runs |
| joint | runs | q4 and q5 downsampled, q1 to q3 native | q1 to q3 approximate, q4 and q5 native |

### Queries

The adapter translates each query's PromQL text: `[sum|count|min|max|avg [by (labels)]] (f(m[w]))`, with `f` one of `sum_over_time`, `count_over_time`, `min_over_time`, `max_over_time`, `avg_over_time`, `quantile_over_time(φ, …)`, `rate` and `increase`.
Any other text is refused at install.
A query at `T` reads `time > T − w AND time <= T`, as PromQL's range `(T − w, T]`.

- `quantile_over_time(φ)` is `percentile_cont(φ) WITHIN GROUP (ORDER BY value)` per series: rank φ·(n − 1) with linear interpolation, as PromQL, except that InfluxDB rounds the interpolation fraction to 6 decimals (the 0.99 quantile of 1..60 is 59.409999, not 59.41). The answer is off by at most 10⁻⁶ of the gap between the two neighbouring values.
- `rate` and `increase` are Prometheus `extrapolatedRate` written in SQL: each step where the counter goes down adds the new value, then the increase is extrapolated to the range's ends (the 1.1 × average-gap threshold and the clamp at zero), and divided by the range for a rate. These are the same rules as ClickHouse's query-time rate.
- `sum by (job)` of `sum_over_time` or `count_over_time` is one grouped aggregate over the rows; other aggregations over per-series values are nested queries.

### Downsampling

InfluxDB 3 has no materialized views or continuous queries. Its documented way to precompute is the processing engine: a Python plugin, usually behind a scheduled trigger (`every:10s`), queries the last interval and writes aggregates into another table.
A scheduled trigger runs on wall-clock time, and the harness replays data time faster than that.
So the adapter installs the plugin ([influxdb3_downsample.py](../system-bench/src/engines_external/influxdb3_downsample.py)) behind a request trigger, and calls it after each chunk is written, with the SQL that downsamples that chunk.
The plugin's work is therefore measured as ingest work.

Buckets are `gcd(window, evaluation interval)` wide, right-closed, and stored at their end time:

- `sum`, `count`, `min`, `max` over time: one row per bucket and series, or per bucket and group when the outer aggregation can read rows directly (`sum` of sums or counts, `max` of maxima, `min` of minima). `avg_over_time` stores sum and count.
- `rate` and `increase`: per bucket and series, the sample count, first and last time and value, and the increase inside the bucket. The query adds the step between adjacent buckets, with the same rule for a counter that goes down, then extrapolates as at query time.
- `quantile_over_time`: no exact downsample. A quantile cannot be combined from per-bucket values, and InfluxDB has no mergeable quantile state.

The last value cache (at most 10 newest values per series) and the distinct value cache (distinct tag values) do not answer aggregates over a window, so no variant uses them.

### Approximate functions

DataFusion's `approx_percentile_cont` (t-digest) is the only approximate function that fits these suites. `approx_distinct` (HyperLogLog) exists, but no suite query counts distinct values.

## Where InfluxDB differs from the truth

- Exact quantiles differ by at most 10⁻⁶ of the gap between the two neighbouring values (`percentile_cont` rounds its interpolation fraction to 6 decimals).
- `approx_percentile_cont` does not interpolate as PromQL. On 60 values per series it answered within two ranks of the exact quantile in the conformance tests (the 0.99 quantile of 1..60: 59.9 instead of 59.41).
- Every other shape is exact, except in the last bits of a floating-point sum (summation order).
- Line protocol cannot carry NaN or infinite values: a chunk with one fails.
- A label named `time` or `value` collides with a column of the table: refused.
- Timestamps must be after 0.

## Measurement

- CPU and memory: the container's cgroup (`--server-cgroup-directory`, `--server-ssh-host`).
- Query wall time per request is recorded; InfluxDB reports no CPU per query.
- An ingest step's wall time is mostly the wait for the write-ahead log flush (1 s by default): a write is acknowledged after the flush. A downsampled arm waits twice per chunk, for its raw rows and for the plugin's rows. This is idle time, not CPU.
- Stored bytes: the database's Parquet files (`system.parquet_files`). The server writes Parquet only when it snapshots its write-ahead log (by default every 600 flushes, about 10 minutes of wall-clock writing). A replay of the suites is shorter than that, so the rows stay in the write-ahead log files and in memory, and the stored bytes are 0. The server's memory (cgroup) is the number to compare; the run commands also record the size of the data directory after each run.

## Commands

```sh
LISTEN_HOST=10.0.0.2 scripts/extbench-up-influxdb3.sh up /data/influxdb3 2,4,6,8 0 18181   # prints the cgroup
scripts/influxdb3-variants.sh <run-directory>
approxbench benchmark-external run --run-directory <run-directory> --engine influxdb3 \
    --variant influxdb3.native --variant influxdb3.downsampled --variant influxdb3.approximate \
    --influxdb3-url http://10.0.0.2:18181 --server-cgroup-directory <cgroup> --server-ssh-host 10.0.0.2
scripts/extbench-up-influxdb3.sh down /data/influxdb3
```

Conformance tests against a real server: `AQPBM_INFLUXDB3_URL=http://10.0.0.2:18181 cargo test -p system-bench --test influxdb3_conformance -- --ignored --test-threads 1`.
