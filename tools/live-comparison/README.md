# Live comparison of two running systems

`comparison.py` sends every query of an ASAPPlanner workload file to AsapDB and to a Prometheus or
VictoriaMetrics that holds the same samples, for as long as it runs, and serves on `:9100/metrics`
what it measured: latency, answers, relative error, and the size of each system's data on disk.
Its docstring lists the metrics and the settings.

It is for watching two systems live, in Grafana. AsapDB's `demo/` runs it in Docker Compose. For
numbers to publish, use the scheduled runs of `asapbench`, which run one system at a time.

```sh
docker build -t live-comparison tools/live-comparison
python3 -m unittest discover -s tools/live-comparison     # tests
```
