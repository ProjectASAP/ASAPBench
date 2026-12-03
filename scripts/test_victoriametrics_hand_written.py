"""Tests of scripts/victoriametrics-hand-written.py (no server).

    python3 -m unittest scripts/test_victoriametrics_hand_written.py
"""

import importlib.util
import json
import shutil
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
SPEC = importlib.util.spec_from_file_location(
    "victoriametrics_hand_written", REPO / "scripts" / "victoriametrics-hand-written.py"
)
hw = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(hw)


def workload(name, texts, window_ms=60_000, interval_ms=10_000):
    return {
        "name": name,
        "queries": [
            {
                "id": f"q{i + 1}",
                "texts": [{"language": "PromQl", "text": text}],
                "window_ms": window_ms,
                "evaluation_interval_ms": interval_ms,
            }
            for i, text in enumerate(texts)
        ],
        "data": [],
    }


def deployment(texts, **kw):
    return hw.hand_written(workload("w", texts, **kw))["victoriametrics_hand_written"]


class Shapes(unittest.TestCase):
    def test_grouped_sum_is_a_stream_aggregation_by_the_group(self):
        d = deployment(["sum by (job) (sum_over_time(latency[1m]))"])
        self.assertEqual(
            d["stream_aggregations"],
            [{"query": "q1", "metric": "latency", "selector": "latency", "interval_ms": 10_000,
              "by": ["job"], "outputs": ["sum_samples"]}],
        )
        self.assertEqual(d["recording_rules"], [])
        q = d["queries"][0]
        self.assertEqual(q["expr"], "sum_over_time(latency:10s_by_job_sum_samples[60s] offset -4500ms)")
        self.assertEqual(q["time_step_ms"], 10_000)
        self.assertIsNone(q["difference"])

    def test_grouped_count_sums_the_counts(self):
        q = deployment(["sum by (job) (count_over_time(latency[1m]))"])["queries"][0]
        self.assertEqual(q["expr"], "sum_over_time(latency:10s_by_job_count_samples[60s] offset -4500ms)")
        self.assertIsNone(q["difference"])

    def test_per_series_max_keeps_every_label(self):
        d = deployment(["max_over_time(latency[1m])"])
        self.assertIsNone(d["stream_aggregations"][0]["by"])
        self.assertEqual(d["queries"][0]["expr"], "max_over_time(latency:10s_max[60s] offset -4500ms)")

    def test_other_outer_aggregate_runs_over_the_per_series_output(self):
        d = deployment(['avg by (job) (max_over_time(latency{job="a"}[1m]))'])
        self.assertEqual(d["stream_aggregations"][0]["selector"], 'latency{job="a"}')
        self.assertIsNone(d["stream_aggregations"][0]["by"])
        self.assertEqual(
            d["queries"][0]["expr"], "avg by (job) (max_over_time(latency:10s_max[60s] offset -4500ms))"
        )

    def test_pane_is_the_gcd_of_window_and_interval(self):
        d = deployment(["max_over_time(latency[1h])"], window_ms=3_600_000, interval_ms=60_000)
        self.assertEqual(d["stream_aggregations"][0]["interval_ms"], 60_000)
        self.assertEqual(d["queries"][0]["expr"], "max_over_time(latency:60s_max[3600s] offset -29500ms)")
        self.assertEqual(hw.stream_pane_ms(90_000, 60_000), 30_000)
        self.assertIsNone(hw.stream_pane_ms(60_000, 1_500))  # 500 ms: not whole seconds
        self.assertIsNone(hw.stream_pane_ms(7_000, 7_000))  # does not divide a day

    def test_quantile_rate_and_avg_of_quantile_are_recording_rules(self):
        d = deployment([
            "quantile_over_time(0.99, latency[1m])",
            "avg by (job) (quantile_over_time(0.9, latency[1m]))",
            "sum by (job) (rate(requests_total[1m]))",
        ])
        self.assertEqual(d["stream_aggregations"], [])
        records = [r["record"] for r in d["recording_rules"]]
        self.assertEqual(records, [
            "series:latency:quantile_over_time_0_99_1m_q1",
            "job:latency:avg_quantile_over_time_0_9_1m_q2",
            "job:requests_total:sum_rate_1m_q3",
        ])
        rate = d["recording_rules"][2]
        self.assertEqual(rate["expr"], "sum by (job) (rate(requests_total[1m]))")
        self.assertEqual(rate["interval_ms"], 10_000)
        self.assertEqual(rate["group"], "w-q3")
        self.assertTrue(rate["reads_counters"])
        self.assertEqual(rate["longest_range_ms"], 60_000)
        self.assertFalse(d["recording_rules"][0]["reads_counters"])
        self.assertEqual([q["expr"] for q in d["queries"]],
                         [f"last_over_time({r}[10s])" for r in records])

    def test_unknown_text_is_still_a_recording_rule(self):
        d = deployment(["topk(3, max_over_time(latency[5m]))"])
        self.assertEqual(d["recording_rules"][0]["record"], "query:q1")
        self.assertEqual(d["recording_rules"][0]["longest_range_ms"], 300_000)

    def test_same_query_twice_gets_two_rules(self):
        d = deployment(["quantile_over_time(0.5, latency[1m])"] * 2)
        self.assertEqual(len({r["record"] for r in d["recording_rules"]}), 2)

    def test_same_stream_output_twice_is_no_plan(self):
        reason = hw.hand_written(workload("w", ["max_over_time(latency[1m])"] * 2))
        self.assertIsInstance(reason, str)
        self.assertIn("latency:10s_max", reason)


class RunDirectory(unittest.TestCase):
    def test_showcase_variants(self):
        with tempfile.TemporaryDirectory() as tmp:
            run = Path(tmp) / "run"
            (run / "workloads").mkdir(parents=True)
            for spec in (REPO / "suites" / "showcase-1m").glob("*.workload.json"):
                shutil.copy(spec, run / "workloads" / spec.name.replace(".workload", ""))
            hw.write_run_directory(run)
            variant = run / "plans" / hw.VARIANT
            self.assertEqual(
                json.loads((variant / "variant.json").read_text()),
                {"substitutions_allowed": True, "run_by_default": False},
            )
            self.assertEqual(
                json.loads((run / "plans" / hw.NATIVE / "variant.json").read_text()),
                {"substitutions_allowed": True, "plans": False, "run_by_default": False},
            )
            plans = {p.name.split(".")[0] for p in variant.glob("*.plan.json")}
            self.assertEqual(plans, {"avg_quantile", "count", "joint", "max", "quantile",
                                     "quantile_rank", "sum_over_time", "sum_rate"})
            joint = json.loads((variant / "joint.plan.json").read_text())["victoriametrics_hand_written"]
            self.assertEqual([q["precompute"] for q in joint["queries"]],
                             ["recording rule"] * 3 + ["stream aggregation", "recording rule"])
            with self.assertRaises(SystemExit):
                hw.write_run_directory(run)


if __name__ == "__main__":
    unittest.main()
