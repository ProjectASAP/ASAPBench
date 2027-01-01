# `aqpbm-datagen` Design

`aqpbm-datagen` generates data based on the requirement it received.
Generated data can be a single column or a table, as requested.
`aqpbm-datagen` depends on no other crate in this workspace.

## Input

`aqpbm-datagen` takes argument about "description" of data shape.
The description includes:

- column number
- column label
- data range of one column
- column data distribution
  - different distribution takes different parameters
- special rule
  - increment only, at this moment

The input requirement can be defined as this:

```rust
pub struct TableDescription {
    pub column_num: u32,
    pub column_label: Vec<String>,
    pub column_spec: Vec<ColumnSpec>,
    pub column_connected: Vec<Vec<String>>, // column label describes what columns are related
    pub row_num: u64,
}

pub struct ColumnSpec {
    pub distribution: DataDistribution,
    pub shift: Option<f64>, // if the data should not range from 0 or normal range of that distribution
    pub cardinality: Option<u64>, // if the data needs a range, the cardinality talks about it
    pub special_rule: u32, // bit mask about special_rule; 0 means no special rules
    pub data_type: String, // defines which case of enum ColumnData should be chosen from
    pub string: Option<StringOpts>, // if this column is about string data, description about how string looks like
    pub child_of: Option<usize>, // index of an earlier string column this one nests under; see child_of below
    pub fan_out: Option<u64>, // children per parent value; required with child_of
    pub scale_by: Option<usize>, // index of an earlier string column whose values scale this f64 column; see scale_by below
    pub scale_range: Option<[f64; 2]>, // [lo, hi] the per-label factors are log-uniform in; required with scale_by
    pub key_offset: Option<KeyOffset>, // Add: a number added to every i64, u64 (wrapping) or f64 key; Prefix: a text put before every string key
}

enum DataDistribution {
    Zipf(ZipfParameter),
    Uniform(UniformParameter),
    Normal(NormalParameter),
    Pareto(ParetoParameter),
}

struct ZipfParameter {
    pub skewness: f64,
    pub population_size: u64,
    pub seed: u64,
}

struct UniformParameter {
    pub lower_bound: f64,
    pub upper_bound: f64,
    pub seed: u64,
}

struct NormalParameter {
    pub mean: f64,
    pub standard_deviation: f64,
    pub seed: u64,
}

struct ParetoParameter {
    pub alpha: f64, // shape
    pub scale: f64, // minimum value
    pub seed: u64,
}
```

`special_rule` bit map contains the following at this moment:

- **0b0**: no rules
- **0b0001**: monotonically increase

### column_connected

Sometimes, some data are related across columns.
For example, source-ip and destination-ip are together to form a heavy flow.
Thus, the field `column_connected` is used to describe such relation.
`column_connected` use label to describe which columns are related to each other.
The requirement is: columns related to each other needs to have identical distribution and distribution parameter.
They will be generated once, and processed to meet the need.

### child_of

Labels are often hierarchical: a service lives in one region, an endpoint in one service.
A column with `child_of: <index>` and `fan_out: f` nests under the earlier column at that index:
its value is the parent row's value, a `.`, and a child index in `[0, f)`.
The child index is drawn from the column's own `distribution` (its 0-based rank in the domain), so the usual skew and seed options pick it,
independently of the parent: every parent value shares one child distribution and has at most `f` distinct children.

```yaml
- data_type: string
  child_of: 0        # nests under column 0, e.g. "abcd" -> "abcd.7"
  fan_out: 25
  distribution: {kind: zipf, skewness: 1.1, population_size: 25, seed: 2}
```

Each of the following is a description error:

- `child_of` without `fan_out`, or `fan_out` without `child_of`
- `child_of` naming the column itself, a later column, or no column (a parent is generated first)
- a parent that is not `data_type: string`, or a child that is not
- `fan_out` of 0, or one that disagrees with the distribution's domain size (an unbounded distribution has none)
- `cardinality` or a `string:` block on a child column (its distinct count is the parent's times `fan_out`, and it is not rendered from a rank)

`configs/datagen/hydra_hier.yaml` uses it for a region → service → endpoint hierarchy.

### scale_by

A value column drawn independently of the labels gives every group the same distribution.
A `data_type: f64` column with `scale_by: <index>` and `scale_range: [lo, hi]` multiplies each row's value
by a factor fixed per distinct value of the earlier string column at that index.
The factor is `lo·(hi/lo)^u`, log-uniform in `[lo, hi]`, with `u ∈ [0, 1)` a hash of the label value and the column's seed:
the same label always gets the same factor, whatever the row count, and a new seed gives new factors.
The draws themselves are unchanged, so a Pareto column keeps its tail index and each group's scale moves.

```yaml
- data_type: f64
  scale_by: 1        # each service's latencies × its own factor in [1, 10]
  scale_range: [1.0, 10.0]
  distribution: {kind: pareto, alpha: 2.0, scale: 1000.0, seed: 5}
```

Each of the following is a description error:

- `scale_by` without `scale_range`, or `scale_range` without `scale_by`
- `scale_by` naming the column itself, a later column, or no column, or a column that is not `data_type: string`
- a scaled column that is not `f64` (an integer column would round the scaled value)
- a `scale_range` without `0 < lo <= hi`

`configs/datagen/hydra_http_latency.yaml` scales latency by service.

## Output

The output is a struct containing data:

```rust
pub struct GeneratedTable {
    pub column_num: u32,
    pub column_title: Vec<String>,
    pub data: Vec<ColumnData>,
    pub row_num: u64,
}
```

and the `ColumnData` is defined as:

```rust
enum ColumnData {
    Int64(Vec<i64>),
    Float64(Vec<f64>),
    Unsigned64(Vec<u64>),
    String(Vec<String>),
}
```

This output can satisfies both single column generation (used by sketch insertion) and table generation (query processing).
Each column can be passed to downstream with transfer of ownership and peel out the data directly.

To make sure `column_num` and actual column count in `data`, helper function to check is required.

To make sure each column has the same length, helper function to check is required.

## Time series

`TimeSeriesDescription` generates labelled time series instead of a table:
`series_num` distinct label sets, each sampled every `sample_interval_ms` for
`duration_ms` from `start_ms`.

```rust
pub struct TimeSeriesDescription {
    pub labels: Vec<SeriesLabelSpec>,       // label name, cardinality, Zipf skewness (0 = uniform)
    pub series_num: u64,                    // distinct label sets; at most the product of the cardinalities
    pub start_ms: i64,                      // start of the window; the first sample is one interval after it (default 0)
    pub sample_interval_ms: u64,            // milliseconds between two samples of one series
    pub duration_ms: u64,                   // floor(duration_ms / sample_interval_ms) samples per series; at least one interval
    pub value_distribution: DataDistribution, // drawn independently per series; its seed is mixed with `seed`
    pub counter: bool,                      // value = running sum of the draws, each floored at 0
    pub seed: u64,                          // fixes the label sets and, with the distribution's seed, every value
}

pub struct SeriesLabelSpec {
    pub name: String,      // values are `{name}_0` .. `{name}_{cardinality-1}`
    pub cardinality: u64,
    pub skewness: f64,     // skew of each draw; see below for the series returned
}
```

`generate()` draws the label sets; `samples()` on the result yields
`Result<(&[(name, value)], timestamp_ms, value)>` time-major, drawing values
lazily. `into_samples()` yields the same samples from an iterator that owns
the series, as `Result<(series_index, timestamp_ms, value)>`, for a reader
that keeps the iterator beyond the borrow (the harness's refresh chunks);
series `i`'s labels are `labels[i]` of the consumed series, so a reader
takes `labels` before calling it. `samples_of_series(range)` yields the
same samples for the series in `range` only, as a `SeriesRangeSamples`
iterator of `Result<(series_index, timestamp_ms, value)>`.

- **Timestamps:** series `i`'s samples sit at `start_ms + k * sample_interval_ms`
  for every `k >= 1` with `k * sample_interval_ms <= duration_ms`
  (`sample_offsets_ms`). The samples cover `(start_ms, start_ms + duration_ms]`,
  the left-open window that evaluations use: with a 10 s interval over 60 s,
  windows `(t - 10 s, t]` at t = 10 s, ..., 60 s each hold exactly one sample
  of each series. A duration shorter than one interval is refused.
- **Seeds:** label sets come from `seed`. Series `i`'s values come from its own
  stream, seeded `series_stream_seed(s, i) = splitmix64(s ^ splitmix64(i))`
  with `s = seed ^ value_distribution.seed`, so the distribution's own seed
  changes every value and leaves the label sets alone. At 0 it leaves `seed`
  alone in charge.
- **One grid and one seed rule for every generator:** the harness of
  `aqpbm-core` (`harness/data.rs`) draws the use cases' synthetic series
  through the same `sample_offsets_ms` and `series_stream_seed`, and keeps
  only its label templates and phases on top.
  A use-case group of 3 series from `Normal(0.45, 0.08)` with seed 22 and a
  `TimeSeriesDescription` with one label of cardinality 3, `seed: 0` and the
  same distribution give the same timestamps and bit-identical values per
  series index.
- **Label skew:** `skewness` is the skew of each draw. Series are distinct label
  sets, so once a heavy set is taken the next series must use another one.
  Far below the product of the cardinalities the series keep the draw skew;
  as `series_num` approaches the product they approach uniform, and at the
  product every set is used once. Label sets are drawn repeatedly, keeping
  each new one; when the product is at most 4 x `series_num`, they come
  instead from weighted sampling without replacement over every set (key
  `u^(1/w)`, `w` the product of the set's Zipf weights), which gives the same
  distribution in one pass and always succeeds.
- **Values by time:** `values_by_time()` gives a series' value at a timestamp
  without the draws before it, for a generator that runs without end. Sample
  `k` of series `i` is one draw from its own stream; a counter adds `k * b` to
  it, `b` the distribution's upper bound, so it never decreases. These are not
  the values of `samples()`.
- **Counter overflow:** a counter whose running sum passes 2^53, where an `f64`
  stops counting by ones, yields one `Err` naming the series and timestamp,
  and the iterator ends there. A plain series never fails.

With default features the crate depends only on serde, rand, rand_distr,
rand_xoshiro and thiserror, so another workspace can use it as a git
dependency without the benchmark. The `files` feature adds serde_json and
serde_norway for `TableDescription::from_path`; `import` adds polars, csv,
chrono, flate2 and anyhow for external datasets; `remote-write` adds prost, snap
and ureq to send series to a server; `schema` adds schemars, so `aqpbm-core` can
export a JSON schema of its report records, whose
`workload` field holds a description.

## Sample data for an AsapDB workload

`send-workload-data` sends endless data for the metrics of an AsapDB workload
file to a Prometheus Remote Write URL (AsapDB, Prometheus or VictoriaMetrics):

```sh
docker build -f aqpbm-datagen/Dockerfile -t send-workload-data .
docker run --rm -v ./workload.json:/workload.json:ro send-workload-data \
  --workload /workload.json --url http://asapdb:8088/api/v1/write
```

It reads `data_workload.sources` (`src/workload_metrics.rs`) and sends each
metric there with the declared type, `series_count`, labels and
`sample_interval`, in real time, until SIGTERM.

- **Same file, same samples.** Timestamps are multiples of the sample interval,
  and a value depends only on the metric, the series and the time. Two senders
  can feed AsapDB and the system it is compared with, and a counter goes on
  after a restart. Samples that a server does not accept in time are left out
  for that server. On processors of different kinds, the last digit of a gauge
  value can differ.
- **Not declared:** a metric without `sample_interval` gets one sample per
  second, one without `metric_type` is a gauge, and a gauge without
  `column_magnitudes` lies between 1 and 100. When `series_count` is larger
  than the declared labels allow, the series get an `instance` label, or
  `instance_2` when the workload declares `instance` itself.
- **Gauges differ between groups,** so that the lines of a graph by any one label do
  too. Each value of each label has its own level, which rises and falls a little
  within 30 minutes. A series lies at the mean of its labels' levels, with noise of a
  quarter of the range. High values are rare, as for latencies: the range is used on a
  log scale, or evenly when it starts at 0. Without labels there is only the noise.
- **Label values:** every value of every label is used when there are as many
  series as the label has values; fewer series have one value each.
- **Histograms** get their `_bucket`, `_sum` and `_count` series. What one of the
  entries `X`, `X_bucket`, `X_sum` and `X_count` declares holds for all three, and
  entries that disagree are refused. The declared number of `le` values counts
  `+Inf`; the default is 12. Each label set has all of its buckets, so the number of
  `_bucket` series is rounded down to a multiple of the number of `le` values, but
  not below one label set.
- **Labels** have the values `job_0`, `job_1`, and so on, so a query for one
  certain value finds no data.
- **Refused:** SQL workloads, native histograms, Prometheus summaries, a label
  in two entries of `distinct_values_per_label_set` or twice in one, `le` in one,
  and more combinations there than the labels' own counts allow.
- **Past samples first:** see [Backfill](#backfill).
- **When the server does not answer, or answers 429 or 5xx,** it goes on with the
  other series at once, and tries the refused ones again until the next samples are
  due. It pauses only when the server has refused all of them in a row. Any other
  refusal, and a redirect, ends it with code 1.
- **When samples are left out,** it says so and why on standard error. The series
  left out are the first to be sent next time. It also reports a server that has
  refused everything for 5 seconds. The end of either is reported after 5 seconds.

### Backfill

A query over 10 minutes has a complete answer only after 10 minutes of data. With
`--backfill-seconds 660`, the samples of the last 660 seconds are sent first, as fast
as the server takes them:

```text
backfill done in 2.3 s: 1324000 samples up to Unix time 1798803122 s, 0 of them refused by the server
```

- **No gap and no duplicate.** The samples that become due during the backfill are part
  of it, and real time goes on with the next ones. The default, 0, sends no past
  samples.
- **In the order of time,** over all metrics. Up to four requests are sent at the same
  time, and all samples of one time are answered before the next ones are sent. AsapDB
  may drop a
  sample that is older than the newest one of any metric.
- **Only one sender may backfill an AsapDB.** AsapDB drops samples that are older than
  the newest one it has from any sender, and answers as if it had taken them. A second
  sender with other series would lose most of its backfill and still report 0 refused.
- **Two senders for two servers need no common start time.** They begin that many seconds before their
  own start, so the one that starts later also begins later. At the times that both
  send, the values are the same, those of counters too. So once both have finished,
  both servers have the same samples for every window that is not longer than the
  backfill. Make it a little longer than the longest window: AsapDB does not use the
  window in which its data begins, and counts its samples as `dropped_late`.
- **To wait for the end of it,** give `--backfill-done-file /tmp/backfill-done`. The
  sender creates this empty file when the server has answered the whole backfill, at
  once without one, and removes a file left from an earlier run when it starts. It ends
  at once when it cannot write there. In Docker Compose, another service can then wait
  with `condition: service_healthy`:

  ```yaml
  healthcheck:
    test: ["CMD", "test", "-e", "/tmp/backfill-done"]
    interval: 1s
    start_period: 5m
  ```
- **A server that does not answer, or answers 429 or 5xx,** gets the same request again
  until it takes it. The sender reports a server that has refused everything for 5
  seconds, and every 10 seconds how far the backfill is behind.
- **A server that answers 400** will never take all of the request. These samples count
  as refused in the last line, and the sender goes on. The sender knows only what the
  server answers, not what it drops without saying so.

**After a restart of the sender,** the backfill should fill the time in which it did not
run. What it does depends on the server:

- **Prometheus** answers 400 for the samples that it has, and takes the missing ones.
  This needs an unchanged workload file: a new series that shares a request with series
  that Prometheus has loses its backfill.
- **AsapDB** without allowed lateness drops samples of windows that it has finished, and
  answers as if it had taken them. So answers over the time of the restart can miss
  samples: after a pause of 3 seconds, `count_over_time` over 1 minute gave 58 instead
  of 60.
- **VictoriaMetrics** stores the samples that it gets a second time. This doubles
  `count_over_time` and `sum_over_time`, but not rates, averages and quantiles. Start
  it with `-dedup.minScrapeInterval=1ms` to avoid that.

## Bursts

Real traffic is not smooth: some intervals carry much more data than others.
`BurstSpec` adds such bursts on top of a generated stream:

```rust
pub struct BurstSpec {
    pub interval_rows: usize,   // rows per interval
    pub burst_intervals: usize, // how many intervals get a burst
    pub extra_fraction: f64,    // extra rows per burst interval, relative to its size
    pub seed: u64,
}
```

The stream is cut into intervals of `interval_rows` rows.
`burst_intervals` of them are picked at random, and each picked interval gets extra rows resampled from its own rows.
The base stream is kept as is, so a burst only adds rows.
The same spec and seed always give the same stream.
`asapbench sketch-bench run` sets it with `--burst-interval-rows`, `--burst-intervals` and `--burst-extra-fraction`.

## External datasets

Besides generating data, `aqpbm-datagen` can load a recorded dataset into the same `GeneratedTable` (feature `import`).
A consumer then sees the same table shape as a synthetic run.

`ExternalTableDescription` describes what to load:

- `source`: the dataset format: `boom`, `google`, `alibaba`, or `custom` (a CSV, optionally gzip-compressed)
- `dataset`: the file, relative to the data root (`$ASAP_DATASETS`, else `datasets/`)
- `mode`: `scalar` (one value column) or `grouped` (values with group columns); `keyed` is not implemented yet (issue #122)
- `value_column`, `group_columns`, `timestamp_column`: which columns to read
- `end_timestamp_column`: the column where a row's interval ends (`custom` only); without it, rows are points in time
- `key_columns`: for `keyed` mode only, so refused at this moment
- `table`: the table of the dataset; `google` only reads `task_usage` (the default)
- `variate`: which variate of a multivariate BOOM target to read
- `timestamp_unit`: the unit of the timestamp column (`seconds`, `milliseconds`, `microseconds` or `nanoseconds`), read by `alibaba` (default milliseconds) and `custom` (default nanoseconds)
- `window`: the half-open time window to load
  - a bare integer is read as Unix nanoseconds whatever `timestamp_unit` says; an RFC 3339 timestamp, or a date and time without a zone (read as UTC), is also accepted
- `sort_by_start_time`: sort the rows by start time after loading (default true)
- `min_records`: a window with fewer records fails; an empty window is skipped

Loading, decompression, validation, ordering and window selection all happen in `aqpbm-datagen`.
A missing value, a malformed row, NaN or infinity fails loudly instead of being skipped.
Example descriptions are in `configs/workloads/`.

## What is promised

- **Determinism:** The same description always produces the same column.
- **Generation never runs inside a timed region:**
  - By default the whole column exists before timing starts.
- **Stays in Memory:** Generated data stays in memory and will be consumed through transfer of ownership

## Open questions

- **Reproducing a recorded trace with a synthetic description.** Matching its frequency distribution is within reach, and matching its arrival order and burstiness needs more detailed spec.
- The other option approximates a trace by its value distribution alone, at the cost of saying so wherever such a result is reported.
