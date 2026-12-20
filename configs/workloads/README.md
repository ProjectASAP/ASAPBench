# External workload specs

These specs select one bounded workload from the external trace trees used by
the metrics-observability benchmark. They contain logical paths only; pass the
root of the data tree with `--data-root` (default: `$ASAP_DATASETS`, else
`datasets` in the current directory).

For example:

```sh
approxbench sketch-bench run \
  --external-table configs/workloads/google/task-usage-cpu.yaml \
  --data-root <data-dir> \
  --variant count-min-sketch --library sketch_oxide --config 'rows=5 cols=2048' --dtype f64 \
  --metrics throughput --operations insert
```

The loader materializes one selected file and one half-open time window before
measurement. Point records use `[start, end)` membership; interval records are
included only when both endpoints are inside the selected window. Malformed
rows, missing selected fields, NaN, and infinities fail the invocation.

For complete one-minute tumbling windows, use the standard-library sweep
driver. It invokes one benchmark process per window and appends JSONL records:

```sh
python3 scripts/dataset_tools/run_external_sweep.py \
  --external-table configs/workloads/google/task-usage-cpu.yaml \
  --data-root <data-dir> \
  --start 1970-01-16T04:52:15Z --end 1970-01-16T05:52:15Z \
  -- --variant hyperloglog --library sketch_oxide --config lg_k=12 --dtype f64 \
     --metrics throughput --operations insert
```

The sweep runs `approxbench` from `PATH`; `--approxbench` names another one.

Keyed external workloads are intentionally separate from this first slice and
are tracked in issue #122.

Users may benchmark their own headered CSV or `.csv.gz` without adding a
source-specific adapter. A custom spec names the timestamp, optional interval
end, value, and grouping columns:

```yaml
source: custom
dataset: my-trace/events.csv.gz
mode: grouped
timestamp_column: timestamp_ms
end_timestamp_column: end_ms
timestamp_unit: milliseconds
group_columns: [service]
value_column: key
window: {start: "1970-01-01T00:00:00Z", end: "1970-01-01T00:01:00Z"}
min_records: 10000
```

A window bound is an RFC 3339 time or a bare integer, and a bare integer is read
as Unix nanoseconds whatever `timestamp_unit` says.
`dataset` remains a logical path resolved below `--data-root`; it and the
selected window are recorded in the report's workload descriptor.
