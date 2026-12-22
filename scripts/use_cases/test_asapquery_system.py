#!/usr/bin/env python3

import os
import tempfile
import unittest

import asapquery_system


def entry(query_id, text, times):
    return {"id": query_id, "evaluation_times_ms": times,
            "query": {"texts": [{"language": "PromQl", "text": text}]}}


class PlannerInputTest(unittest.TestCase):
    def test_the_repeat_interval_is_the_median_gap_and_a_single_evaluation_gets_a_minute(self):
        self.assertEqual(asapquery_system.repeat_interval_ms([0, 60_000, 120_000, 300_000]), 60_000)
        self.assertEqual(asapquery_system.repeat_interval_ms([5, 5]), 60_000)
        self.assertEqual(asapquery_system.repeat_interval_ms([0, 10, 20]), 1000)

    def test_each_query_is_a_group_of_its_own_with_the_metrics_label_names(self):
        config = asapquery_system.controller_config([("q1", "rate(m[5m])", 60_000), ("q2", "sum(n)", 300_000)],
                                                    {"m": ["a", "b"]}, 0.9, 500)
        self.assertEqual([(g["id"], g["queries"], g["repetition_delay_ms"]) for g in config["query_groups"]],
                         [(1, ["rate(m[5m])"], 60_000), (2, ["sum(n)"], 300_000)])
        self.assertEqual({(g["controller_options"]["accuracy_sla"], g["controller_options"]["latency_sla_ms"])
                          for g in config["query_groups"]}, {(0.9, 500)})
        self.assertEqual(config["metrics"], [{"metric": "m", "labels": ["a", "b"]}])


class DestinationsTest(unittest.TestCase):
    def test_each_query_counts_the_requests_answered_forwarded_and_failed(self):
        with tempfile.TemporaryDirectory() as directory:
            with open(os.path.join(directory, "query_engine.log"), "w") as f:
                f.write("x query='rate(m[5m])' destination=asap asap_latency_ms=1\n"
                        "x query='rate(m[5m])' destination=asap asap_latency_ms=1\n"
                        "x query='sum(n)' destination=prometheus total_latency_ms=2\n"
                        "x query='sum(n)' destination=none_native_error total_latency_ms=2\n")
            found = asapquery_system.destinations(directory, {"queries": [
                entry("q1", "rate(m[5m])", []), entry("q2", "sum(n)", []), entry("q3", "max(o)", [])]})
        self.assertEqual(found, {"q1": {"asap": 2}, "q2": {"prometheus": 1, "none_native_error": 1}, "q3": {}})


if __name__ == "__main__":
    unittest.main()
