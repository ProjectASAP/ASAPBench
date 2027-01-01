# Schedule YAML Reference

A schedule YAML file lists the requests that `asapbench system-bench` replays against a system:
which queries, in which languages, and at which times.
The harness writes the workload's data and sends each request at its time.
The parser is [schedule_yaml.rs](../aqpbm-core/src/harness/schedule_yaml.rs).

All times are whole milliseconds.
Nothing in a schedule is random: one file always expands to the same requests.

## Smallest example

Two files in one directory. That directory is the data root.

`cpu.schedule.yaml`:

```yaml
version: 1
name: cpu
span: {start_ms: 1700000000000, duration_ms: 60000}
queries:
  - id: average-cpu
    kind: instant
    texts:
      - {language: PromQl, text: "avg(cpu_usage)"}
repetitive:
  - {query: average-cpu, period_ms: 10000}
```

`cpu.json`, the workload that names it:

```json
{
  "name": "cpu",
  "start_ms": 1700000000000,
  "duration_ms": 60000,
  "data": [
    {
      "metric": "cpu_usage",
      "description": {
        "labels": [{"name": "host", "cardinality": 4}],
        "series_num": 4,
        "start_ms": 1700000000000,
        "sample_interval_ms": 1000,
        "duration_ms": 60000,
        "value_distribution": {"kind": "uniform", "lower_bound": 0.0, "upper_bound": 100.0, "seed": 0},
        "counter": false,
        "seed": 1
      }
    }
  ],
  "schedule": {"query_schedule": "cpu.schedule.yaml"}
}
```

This schedule expands to 6 instant requests, sent at 0, 10, 20, 30, 40 and 50 seconds after `span.start_ms`.
Each asks `avg(cpu_usage)` at its own send time.

A workload points to its schedule with `schedule.query_schedule`.
The path is relative to the data root, not to the workload file.
The data root is `--data-root` of a command, or `data_root` of a comparison file.
Its default is `$ASAP_DATASETS`, else `datasets`.

The `data` block is described in [aqpbm-datagen](./aqpbm-datagen.md).

## Fields

An unknown field is refused at every level.

### Top level

| Field | Type | Required | Meaning |
|---|---|---|---|
| `version` | integer | yes | Must be `1`. |
| `name` | string | yes | A name for the schedule. No command reads it. |
| `span` | mapping | when `repetitive` is not empty | The time that offsets count from, and the length of the repetitive requests. |
| `queries` | list | yes, may be empty | The queries that requests refer to. |
| `repetitive` | list | no, default empty | Rules. Each rule sends one query at a fixed period. |
| `non_repetitive` | list | no, default empty | Single requests, or files of single requests. |

### `span`

| Field | Type | Required | Meaning |
|---|---|---|---|
| `start_ms` | integer | yes | The time that every offset in the file counts from. It is on the same time scale as the data's sample times, normally Unix milliseconds. |
| `duration_ms` | integer, 0 or more | yes | Repetitive requests are sent in `[start_ms, start_ms + duration_ms)`. |

A file without `span` has `start_ms` 0 and `duration_ms` 0. This is allowed only when `repetitive` is empty.

### `queries`

| Field | Type | Required | Meaning |
|---|---|---|---|
| `id` | string | yes | The name that requests use. Unique in the file. |
| `kind` | `instant`, `range`, `labels` or `label_values` | yes | The kind of request the query is sent as, unless a request says otherwise. |
| `texts` | list | for `instant` and `range`: at least one | The query in each language it is written in. |
| `matchers` | list of strings | no, default empty | `labels` and `label_values`: series selectors, sent as `match[]`. |
| `label` | string | for `label_values` | The label whose values are asked. |
| `limit` | integer, 0 or more | no | `label_values`: the most values to return. |
| `lookback_ms` | integer, 0 or more | no | How far before its evaluation time (instant) or its range start (range) the query reads. Not sent to the system. See [Lookback](#lookback). |

A field that the query's kind does not use is accepted and ignored.

Each entry of `texts`:

| Field | Type | Required | Meaning |
|---|---|---|---|
| `language` | `PromQl`, `Sql` or `MetricsQl` | yes | Spelled exactly like this. |
| `text` | string | yes | The query text. |
| `dialect` | string | no | The SQL dialect, for example `ClickHouse`. Any string is accepted by the parser. |

The four kinds:

| Kind | What is asked | Times of a request |
|---|---|---|
| `instant` | The query at one time. | evaluation time, optional step |
| `range` | The query at each step of a time range. | start, end, step |
| `labels` | The label names of the matched series. | start, end |
| `label_values` | The values of one label. | start, end |

### `repetitive`

Each item is one rule.

| Field | Type | Required or default | Meaning |
|---|---|---|---|
| `query` | string | required | The `id` of a query in `queries`. |
| `class` | string | none | A free label for the requests, such as `alert` or `panel`. Results are grouped by class and kind. |
| `kind` | request kind | the query's kind | See [Request kind](#request-kind). |
| `period_ms` | integer | required, above 0 | Time between two requests. |
| `phase_ms` | integer | 0 | Offset of the first request from `span.start_ms`. May be negative. |
| `query_data_age_ms` | integer | 0 | How far the query's end is before the send time. May be negative. |
| `range_span_ms` | integer | required for `range`, `labels`, `label_values` | Length of the time range. |
| `step_ms` | integer, 0 or more | required and above 0 for `range` | The step. Optional for `instant`. |
| `active_after_ms` | integer | none | Offset from `span.start_ms`. Requests are sent only after it, exclusive. |
| `active_through_ms` | integer | none | Offset from `span.start_ms`. Requests are sent only through it, inclusive. |

### `non_repetitive`

Each item is one request, or `{from_file: <path>}`.

| Field | Type | Required or default | Meaning |
|---|---|---|---|
| `query` | string | required | The `id` of a query in `queries`. |
| `class` | string | none | As in a rule. |
| `kind` | request kind | the query's kind | See [Request kind](#request-kind). |
| `offset_ms` | integer | required | Send time, as an offset from `span.start_ms`. May be negative or past the span. |
| `query_data_age_ms` | integer | 0 | How far the query's end is before the send time. |
| `range_span_ms` | integer | see [Evaluation time](#evaluation-time) | Length of the time range. |
| `step_ms` | integer, 0 or more | required and above 0 for `range` | The step. Optional for `instant`. |
| `time_ms` | integer | none | `instant`: evaluation time, as an offset from `span.start_ms`. |
| `start_ms` | integer | none | Other kinds: range start, as an offset from `span.start_ms`. |
| `end_ms` | integer | none | Other kinds: range end, as an offset from `span.start_ms`. |

`from_file` names a JSON Lines file. Its path is relative to the data root.
Each line is one request with the fields above, written as JSON. Blank lines are skipped.
A line cannot name another file.

## Rules

### Send times

A rule sends at

```
span.start_ms + phase_ms + k * period_ms     for k = 0, 1, 2, ...
```

and keeps only the times `t` that meet all of these:

- `t >= span.start_ms`
- `t < span.start_ms + duration_ms`
- `t > span.start_ms + active_after_ms`, when the rule has `active_after_ms`
- `t <= span.start_ms + active_through_ms`, when the rule has `active_through_ms`

So the span's start is inclusive and its end is exclusive.
A rule whose bounds leave no time sends nothing. That is not an error.

A single request is sent at `span.start_ms + offset_ms`. The span does not bound it.

There is no jitter and no spreading. Two rules with the same period and phase send in the same millisecond.

### Evaluation time

The end of a request's query is

- `span.start_ms + end_ms`, when a single request of kind `range`, `labels` or `label_values` gives `end_ms`
- else `send time - query_data_age_ms`

An `instant` request is evaluated at `span.start_ms + time_ms` when it gives `time_ms`, else at that end.

A `range`, `labels` or `label_values` request covers `[start, end]`. Its start is

- `span.start_ms + start_ms`, when a single request gives `start_ms`
- else `end - range_span_ms`
- with neither, the request is refused

A start after the end is refused. A start equal to the end is accepted.

With the defaults, a request asks about the moment it is sent: `query_data_age_ms` is 0.
`query_data_age_ms: 1000` asks about one second before the send time.

### Request kind

A request may set `kind` to send a query as another kind.

- An `instant` query may be sent as `range`, and a `range` query as `instant`. Both use the query's texts.
- A `labels` or `label_values` query can only be sent as its own kind.

### Order and index

The expanded requests are sorted by:

1. send time
2. at the same send time, requests of rules before single requests
3. rules in the order of `repetitive`
4. single requests in the order of `non_repetitive`; the lines of a `from_file` item take the place of that item

Each request gets an `index`, starting at 1, in this order.
Results name requests by index, and `compare-scheduled` matches two runs by it.
With one sender, requests are sent in index order.

### Example

`all-parts.schedule.yaml` uses every part:

```yaml
version: 1
name: all-parts
span: {start_ms: 1700000000000, duration_ms: 60000}
queries:
  - id: average-cpu
    kind: instant
    lookback_ms: 300000
    texts:
      - {language: PromQl, text: "avg(cpu_usage)"}
  - id: cpu-by-host
    kind: range
    lookback_ms: 30000
    texts:
      - {language: PromQl, text: "avg by (host) (avg_over_time(cpu_usage[30s]))"}
  - id: label-names
    kind: labels
    matchers: ["cpu_usage"]
  - id: hosts
    kind: label_values
    label: host
    matchers: ["cpu_usage"]
    limit: 100
repetitive:
  - {query: average-cpu, class: alert, period_ms: 10000}
  - {query: cpu-by-host, class: panel, period_ms: 20000, phase_ms: 5000, query_data_age_ms: 1000, range_span_ms: 30000, step_ms: 5000}
  - {query: hosts, period_ms: 15000, range_span_ms: 60000, active_after_ms: 15000, active_through_ms: 45000}
non_repetitive:
  - {query: label-names, class: manual, offset_ms: 12000, range_span_ms: 60000}
  - {query: cpu-by-host, kind: instant, class: manual, offset_ms: 20000}
  - {query: average-cpu, kind: range, offset_ms: 30000, start_ms: 0, end_ms: 30000, step_ms: 10000}
  - {from_file: more-requests.jsonl}
```

`more-requests.jsonl`:

```json
{"query": "average-cpu", "class": "manual", "offset_ms": 20000, "query_data_age_ms": 5000}
{"query": "hosts", "offset_ms": 61000, "range_span_ms": 60000}
```

It expands to 16 requests. Times are milliseconds after `span.start_ms`.

| Index | Send | Query | Class | Kind | Query end | From |
|---|---|---|---|---|---|---|
| 1 | 0 | `average-cpu` | `alert` | instant | 0 | rule 1 |
| 2 | 5000 | `cpu-by-host` | `panel` | range | 4000 | rule 2 |
| 3 | 10000 | `average-cpu` | `alert` | instant | 10000 | rule 1 |
| 4 | 12000 | `label-names` | `manual` | labels | 12000 | single |
| 5 | 20000 | `average-cpu` | `alert` | instant | 20000 | rule 1 |
| 6 | 20000 | `cpu-by-host` | `manual` | instant | 20000 | single |
| 7 | 20000 | `average-cpu` | `manual` | instant | 15000 | file |
| 8 | 25000 | `cpu-by-host` | `panel` | range | 24000 | rule 2 |
| 9 | 30000 | `average-cpu` | `alert` | instant | 30000 | rule 1 |
| 10 | 30000 | `hosts` | | label_values | 30000 | rule 3 |
| 11 | 30000 | `average-cpu` | | range | 30000 | single |
| 12 | 40000 | `average-cpu` | `alert` | instant | 40000 | rule 1 |
| 13 | 45000 | `cpu-by-host` | `panel` | range | 44000 | rule 2 |
| 14 | 45000 | `hosts` | | label_values | 45000 | rule 3 |
| 15 | 50000 | `average-cpu` | `alert` | instant | 50000 | rule 1 |
| 16 | 61000 | `hosts` | | label_values | 61000 | file |

Rule 3 has period 15000. It skips 0 and 15000 because `active_after_ms: 15000` is exclusive, and keeps 45000 because `active_through_ms: 45000` is inclusive.
Request 16 is sent after the span's end, because the span does not bound single requests.

### Lookback

`lookback_ms` tells the harness how far back a query reads. It is never sent to a system.
The harness uses it for two things:

- `describe-schedule` reports `earliest_read_ms`, the earliest time any request of the query reads: evaluation time minus lookback for `instant`, range start minus lookback for `range`, range start for the other kinds.
- A run marks a request with `window_before_data` when that time is before the first sample of the data.

A query without `lookback_ms` counts as lookback 0 in `earliest_read_ms` and is never marked.

### Limits

- A file may expand to at most `max_schedule_requests` requests, by default 100,000,000. The count covers the requests of rules and single requests, those of a `from_file` file included. Change it with `--benchmark-setting max_schedule_requests=<n>`.
- Every computed time must fit a 64-bit signed integer.

### Names

- A query `id` may be any string. It must be unique in the file.
- `class` and the schedule's `name` may be any string.
- Quote an `id` or `class` that looks like a number where a single request uses it: `query: "7"`. A bare number there is refused.
- The workload's `name`, in the workload JSON, must be letters, digits, `-`, `_` and `.`, must not start with `.`, and must not contain `__`.

### Query texts and how a system chooses one

A query may carry several texts. Each system picks one per request:

| System | Text it sends |
|---|---|
| `victoriametrics` | The first `MetricsQl` text. If there is none, the first `PromQl` text. |
| `asapquery`, `asapquery-backend` | The first `PromQl` text. |
| `clickhouse` | The first `Sql` text with `dialect: ClickHouse`. If there is none, the first `Sql` text without a dialect. |

A query without a text for a system is not an error in the file.
On that system each of its requests fails, and the run goes on.

`victoriametrics`, `asapquery` and `asapquery-backend` receive the text unchanged, through the Prometheus HTTP API.
The text has no placeholders: the request's times go in the API's `time`, `start`, `end` and `step` parameters.
An `instant` request sends `step` only when it has `step_ms`.

`clickhouse` answers `instant` and `range` requests only.
Its text is one `SELECT` without a `FORMAT` clause: the adapter sets the answer's format itself.
The request's times are ClickHouse query parameters:

| Request | Parameters |
|---|---|
| `instant` | `{t:Int64}`: the evaluation time |
| `range` | `{start_ms:Int64}`, `{end_ms:Int64}`, `{step_ms:Int64}` |

The data of each metric is in one table:

- The table is `src_<metric>`. A character of the metric name that is not an ASCII letter, a digit or `_` becomes `_`.
- `ts` is the sample time, `DateTime64(3, 'UTC')`. `value` is the sample value, `Float64`.
- Each label name of the metric is one string column. A series without that label has an empty string.
- `$promql_series_identity` is the series' full label set as JSON.
- A metric with a label named `ts`, `value` or `ts_ms` is refused.

The answer must have these columns:

- The last column is named `value`.
- A `range` answer has a column `ts_ms`, the time of each value in milliseconds. An `instant` answer has none.
- Every other column is a label. An empty value means the series has no such label.
- A column `$promql_series_identity` is read as a whole label set.
- Two rows for the same series and time are an error.

Example of one query in two languages:

```yaml
version: 1
name: cpu-two-languages
span: {start_ms: 1700000000000, duration_ms: 60000}
queries:
  - id: average-by-host
    kind: instant
    lookback_ms: 30000
    texts:
      - {language: PromQl, text: "avg by (host) (avg_over_time(cpu_usage[30s]))"}
      - language: Sql
        dialect: ClickHouse
        text: |
          SELECT host, avg(series_average) AS value
          FROM (
            SELECT host, avg(value) AS series_average
            FROM src_cpu_usage
            WHERE ts > fromUnixTimestamp64Milli({t:Int64} - 30000)
              AND ts <= fromUnixTimestamp64Milli({t:Int64})
            GROUP BY host, `$promql_series_identity`
          )
          GROUP BY host
repetitive:
  - {query: average-by-host, period_ms: 10000}
```

[generated-replay.schedule.yaml](../workloads/generated-replay/generated-replay.schedule.yaml) has a `range` query in both languages.

## What is refused

Reading the file stops at the first problem. The message starts with the file and a line number.
A problem found after the YAML is parsed shows `line 0`; the message then names the item, for example `repetitive[0]`.

Refused when the file is read:

| Condition | Message contains |
|---|---|
| `version` is not 1 | `version 2 is not 1` |
| `version`, `name` or `queries` is missing | ``missing field `name` `` |
| A field that is not listed above, at any level | ``unknown field `speed` `` |
| A value of the wrong type, such as a fraction for a time or a negative `step_ms` | `invalid type` |
| `kind` or `language` is not one of the listed values | `unknown variant` |
| `repetitive` is not empty and there is no `span` | `repetitive requests need a span` |
| `span.duration_ms` is below 0 | `span duration_ms -1 is negative` |
| An `instant` or `range` query has no entry in `texts` | `instant query up has no texts` |
| A `label_values` query has no `label` | `label_values query v has no label` |
| Two queries have the same `id` | `query up is listed twice` |
| A rule or request names a query that is not in `queries` | `query gone is not in queries` |
| `period_ms` is 0 or below | `period_ms 0 is not positive` |
| A `range` request has no `step_ms`, or `step_ms: 0` | `needs a positive step_ms` |
| A `range`, `labels` or `label_values` request has neither `range_span_ms` nor `start_ms` | `needs range_span_ms or start_ms` |
| A `range`, `labels` or `label_values` request starts after its end, for example with a negative `range_span_ms` | `after its end` |
| A request's `kind` cannot send the query, see [Request kind](#request-kind) | `a labels request cannot run the instant query up` |
| The file expands to more than `max_schedule_requests` requests | `expands the schedule to more than` |
| A computed time does not fit a 64-bit signed integer | `outside the range of a 64-bit integer` |
| A `from_file` file is missing, or one of its lines is not a valid request | the file's path and the line number |

Refused in the workload JSON:

| Condition | Message contains | Checked by |
|---|---|---|
| `schedule` names `query_schedule` together with `queries` or `requests`, or names none of them | `a schedule names either its queries and requests files or one query_schedule file` | every command that reads the schedule |
| The workload has no `start_ms` or no `duration_ms` | `needs start_ms and duration_ms` | `run`; `prepare-data` when the workload has `data` or `metrics` |
| The workload has no `data_files`, `data` or `metrics` | `has a schedule and no data to write` | `run` |
| A `data` description starts at or after the workload's end, or ends before it | `the description of metric` | `run`, `prepare-data` |

Refused by `run` when it reads the comparison file, before any system is started:

| Condition | Message contains |
|---|---|
| A workload has a schedule and the comparison has no `schedule` block | `give the comparison a schedule block` |
| The comparison has a `schedule` block and a workload has no schedule | `has no schedule` |
| `repetition` is not `{runs: 1, warmup_runs: 0}`, or an arm has other `runs` | `sends each workload's schedule once per arm` |
| `senders` is 0 | `senders must be at least 1` |
| `senders` is above 1, there is no `speed`, and `written_through` is not `data-end` | `so it needs a speed` |
| `speed` is 0 or below | `must be a positive number` |
| `truth: declared` | `the truth declared` |

Failing during the run, per request, without stopping the run:

| Condition | Error of the request |
|---|---|
| The query has no text the system reads | `no text in a language this engine reads`, or `no SQL text for ClickHouse` |
| A `labels` or `label_values` request on `clickhouse` | `ClickHouse answers instant and range requests, not labels or label values` |
| A ClickHouse answer without the columns above | names the columns it found |

## What belongs where

| Belongs in | What | Field |
|---|---|---|
| Schedule YAML | Queries and their texts | `queries` |
| Schedule YAML | When each request is sent, and the time it asks about | `span`, `repetitive`, `non_repetitive` |
| Workload JSON | Which schedule file | `schedule.query_schedule` |
| Workload JSON | Which requests of the schedule to keep | `schedule.filter` |
| Workload JSON | The data, and the span of it to write | `data`, `metrics`, `data_files`, `start_ms`, `duration_ms` |
| Comparison file | How fast time passes | `speed` |
| Comparison file | How the replay is done | `schedule:` block |
| Comparison file | Which systems | `arms`, `truth` |

The schedule's `span` and the workload's `start_ms` and `duration_ms` are separate. No command compares them.

- The schedule's span is `[start_ms, start_ms + duration_ms)` and bounds the send times of rules.
- The workload's span is `(start_ms, start_ms + duration_ms]` and bounds the samples that are written.

### Workload JSON: `schedule`

| Field | Meaning |
|---|---|
| `query_schedule` | Path of the schedule YAML, relative to the data root. |
| `filter` | Optional. Keeps only some requests. Kept requests keep their index. |

`filter` fields, all optional. A request must pass every one that is given.

| Field | Keeps a request when |
|---|---|
| `after_ms` | its send time is after this time, exclusive. An absolute time, not an offset. |
| `through_ms` | its send time is at or before this time. An absolute time. |
| `classes` | its class is in this list. A request without a class is dropped. |
| `kinds` | its kind is in this list. |
| `queries` | its query `id` is in this list. |
| `sample_fraction` | a fixed hash of its index and `sample_seed` falls below this fraction, from 0 to 1. |
| `sample_seed` | Seed of that hash, default 0. |

A workload may instead name two JSON Lines files, `schedule.queries` and `schedule.requests`.
That form lists every request with absolute times, in send-time order. `derive-schedule` converts it to a schedule YAML.

### Comparison file: `speed` and the `schedule:` block

`speed` is a top-level field of the comparison file. The other fields are inside `schedule:`.
`schedule: {}` takes every default.

| Field | Default | Meaning |
|---|---|---|
| `speed` | none | Run the schedule's time this many times faster. A request is sent no earlier than its send time after the first request, divided by `speed`. Without it, with one sender, each request is sent as soon as the previous one is answered. |
| `written_through` | `send-time` | `send-time`: before each request, write the data through its send time minus the lag. `data-end`: write all data before the first request. |
| `written_through_lag_ms` | 0 | With `send-time`: data is written through this many milliseconds before each send time. May be negative. |
| `senders` | 1 | The most requests that wait for an answer at once. More than 1 needs `speed`, unless `written_through` is `data-end`. |

The block also takes `idle_check_interval_ms`, `samples_per_write`, `harness_late_limit_ms`, `flush_each_write`, `write_batch_samples`, `write_flush_interval_ms`, `pause_after_first_write_ms`, `network_interface` and `query_data_age_bounds_ms`.
They are the flags of the same names in `asapbench system-bench periodic-queries --help` and `compare-scheduled --help`.
The `pause_after_first_write_ms` field (default 0) is for a system that takes samples in after it has acknowledged them: all data before the first request is written at once, and without a pause that request can come before it is ready.

`users: N` simulates N users of the same dashboard: each sends every request, user `u` its copy `u/N` of the query's period later than user 0, for the same evaluation time. It needs a `speed`, and usually more `senders`.
The run's summary has, per repeating query, how many answers arrived before that user's next refresh (`on_time_by_query`).

Compare systems only when they wait equally long for late samples; `scheduled-summary.md` shows each system's server flags.
The same goes for caches of answers, above all with several users, who ask the same queries: `systems/victoriametrics.yaml` turns VictoriaMetrics' off (`-search.disableCache=true`; the adapter also sends `nocache=1`), and `systems/asapdb.yaml` leaves AsapDB's on (`query.result_cache_max_bytes`, 256 MiB).
A request can still be sent before a slow write has finished. `answered_before_data_written` counts the answers to requests sent while a due sample of their window was not written yet.
In a comparison, a request whose truth is such an answer is left out of the errors: `compared` says how many requests are behind them, and `reference_before_data_written` how many are left out. An early answer of the candidate is compared like any other, because what it lacks is its error; `candidate_before_data_written` counts these.

With `send-time`, data is written only as far as the last request needs. Samples after that are not written, and the run's summary counts them in `samples_not_written`.

Example, as in [victoriametrics-generated-replay.yaml](../comparisons/victoriametrics-generated-replay.yaml):

```yaml
name: victoriametrics-generated-replay
measurement: periodic-queries
workloads: [workloads/generated-replay/generated-replay.json]
data_root: workloads/generated-replay
repetition:
  runs: 1
  warmup_runs: 0
speed: 10
schedule:
  written_through: send-time
  written_through_lag_ms: 500
  senders: 8
arms:
  - system: systems/victoriametrics.yaml
    arm: single-node
```

## Commands

Paths in these commands are relative to the current directory. The examples run in the directory of the smallest example.

### Check a schedule

`describe-schedule` reads the workload, expands its schedule, applies the filter, and writes what it found. It contacts no system.

```sh
asapbench system-bench describe-schedule --workload cpu.json --data-root . --output cpu.described.json
```

It prints the number of requests and of queries that have requests: `{"queries":1,"requests":6}`.
The output file has `requests`, `first_send_ms`, `last_send_ms`, and per query:

| Field | Meaning |
|---|---|
| `requests` | Number of requests of the query. |
| `kinds`, `classes` | Number of requests per kind and per class. |
| `evaluation_times_ms` | The evaluation time of every `instant` request and the range end of every other request, sorted. |
| `earliest_read_ms` | See [Lookback](#lookback). |
| `ranges` | Number of `range` requests per step and range length. |
| `instant_steps_ms` | Number of `instant` requests per step. |

A file the parser refuses makes the command fail with the message.

### Prepare the data

`prepare-data` checks the workload's data against its `start_ms` and `duration_ms`, and writes a time-ordered copy for the run. It contacts no system.

```sh
asapbench system-bench prepare-data --workload cpu.json --data-root . --generated-directory prepared
```

`--generated-directory` is needed when the workload has `data` or `metrics`.
The command prints the samples, the series and the first and last sample time.

### Convert a requests file

`derive-schedule` turns a queries file and a requests file into one schedule YAML.
A query becomes a rule when it has two or more requests, all with the same class, kind, data age, range length and step, at one fixed period, and the rule expands back to exactly the same requests.
The other requests become single requests.

```sh
asapbench system-bench derive-schedule --queries queries.jsonl --requests requests.jsonl --data-root . --output cpu.schedule.yaml
```

It then expands the written file and reports whether the requests are the same: `"identical": true`.
`--non-repetitive-file <path>` writes the single requests to a `from_file` file, relative to `--data-root`.
`--regular tolerant` also makes a rule of requests whose gaps are only near one period. That changes the requests.

### Run it

`run` takes a comparison file.

```sh
asapbench system-bench run comparisons/victoriametrics-generated-replay.yaml
```

For each workload with a schedule it runs `prepare-data` and `describe-schedule`, then sends the schedule once per arm.
The run directory gets:

| Path | Content |
|---|---|
| `command-lines.txt` | The command of each step. |
| `schedules/<workload>.json` | The output of `describe-schedule`. |
| `prepared-data/` | The prepared data. |
| `results/<system>/<workload>__<arm>.requests.jsonl.zst` | One line per request: index, send time, outcome, answer, wall time. |
| `results/<system>/<workload>__<arm>.writes.jsonl.zst` | One line per write. |
| `results/<system>/<workload>__<arm>.scheduled.json` | The run's summary. |
| `scheduled-comparisons/` | With `truth`: each arm's answers compared with the truth arm's. |

## Common mistakes

- **A path relative to the wrong directory.** `query_schedule` and `from_file` are relative to the data root, not to the file that names them.
- **Absolute times in a single request.** `time_ms`, `start_ms` and `end_ms` of a single request are offsets from `span.start_ms`. The requests file of the JSON Lines form uses absolute times under the same names.
- **Run settings in the schedule.** `speed`, `senders` and `written_through` are refused in the YAML. They belong in the comparison file, and `speed` is outside its `schedule:` block.
- **A `range` rule without `step_ms` or `range_span_ms`.** Both are required. A `labels` or `label_values` rule needs `range_span_ms`.
- **A language or dialect spelled differently.** `promql` is refused; write `PromQl`. A dialect such as `clickhouse` is accepted by the parser, but ClickHouse then finds no text and every request of the query fails.
- **Expecting the span's end to be sent.** The span's end is exclusive. With `duration_ms: 60000` and `period_ms: 10000`, the last request is at 50000.
- **Expecting data at the first request.** The workload writes samples after its `start_ms`, exclusive. A request sent exactly at that time finds no data.
- **Expecting the whole data to be written.** With `written_through: send-time`, samples after the last request's send time are not written.
- **No `lookback_ms`.** Without it a request is never marked `window_before_data`, even when its window starts before the data.
- **A comparison file without a `schedule:` block,** or with `repetition` other than `runs: 1` and `warmup_runs: 0`.
- **A ClickHouse text whose last column is not named `value`,** or a `range` text without a `ts_ms` column. The request fails.
