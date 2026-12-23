#!/usr/bin/env python3

import argparse
import os
import tempfile
import unittest
from unittest import mock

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


    def test_the_planner_settings_reach_its_input_and_the_records(self):
        parser = argparse.ArgumentParser()
        asapquery_system.add_arguments(parser)
        for given, interval, policy in (([], 60_000, "read_based"),
                                        (["--asapquery-single-evaluation-interval-ms", "5000",
                                          "--asapquery-aggregate-cleanup", "none"], 5000, "none")):
            args = parser.parse_args(given)
            configs = []
            with tempfile.TemporaryDirectory() as root, \
                    mock.patch.object(asapquery_system, "run_planner",
                                      lambda args, config, out: configs.append(config) or (out, None)), \
                    mock.patch.object(asapquery_system, "planned_query_texts", lambda out: ["m"]):
                args.probe_parallel = 1
                asapquery_system.plan(args, {"queries": [entry("q1", "m", [5])]}, {}, root)
            self.assertEqual([(c["query_groups"][0]["repetition_delay_ms"], c["aggregate_cleanup"]["policy"])
                              for c in configs], [(interval, policy)] * 2)
            self.assertEqual(asapquery_system.settings_of(args)["asapquery_aggregate_cleanup"], policy)
        self.assertEqual(asapquery_system.repeat_interval_ms([0, 10, 20], minimum=5), 10)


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
