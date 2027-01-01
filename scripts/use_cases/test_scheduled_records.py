#!/usr/bin/env python3

import json
import os
import tempfile
import unittest
from unittest import mock

import scheduled_records

VICTORIAMETRICS = "VictoriaMetrics"
BACKEND = "ASAPQuery-backend"


def summary(requests):
    group = {"class": "rule", "kind": "instant", "requests": requests, "answered": requests, "failed": 0,
             "wall_ms_median": 1, "wall_ms_p90": 2, "wall_ms_p99": 3, "wall_ms_max": 4}
    writes = {"writes": 1, "samples": 10, "wall_ns": 1e9}
    return {"requests": requests, "answered": requests, "failed": 0, "wall_seconds": 1.0, "samples_not_written": 0,
            "by_class_and_kind": [group], "writes_before_first_request": writes,
            "writes_after_first_request": writes}


def agreement(requests):
    return {"requests": requests, "both_answered": requests, "identical_answers": requests, "candidate_failed": 0,
            "reference_failed": 0, "points": requests, "exact_points": requests, "missing_points": 0,
            "extra_points": 0, "unbounded_error_points": 0, "relative_error_median": 0.0,
            "relative_error_p99": 0.0, "relative_error_max": 0.0, "window_before_data": 0}


def write(path, value):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        json.dump(value, f)


class RecordsTest(unittest.TestCase):
    def test_a_system_that_did_not_run_is_a_row_not_a_crash(self):
        not_run = {"NotRun": {"error": "the server did not start"}}
        result = {"scope": "r", "settings": {}, "requests": 3, "reference": {"system": VICTORIAMETRICS, "summary": not_run},
                  "arms": {"noraw-eps0.01": {"planning": {}, "not_planned": 0,
                                             "candidate": {"system": BACKEND, "summary": not_run, "parts": None}}}}
        record, = scheduled_records.records_of("w", result, "now")
        self.assertEqual((record["latency"], record["writes"]), ([], []))
        self.assertEqual([row["system"] for row in record["totals"]],
                         [VICTORIAMETRICS, BACKEND])
        self.assertTrue(all(row["stopped_because"].startswith("did not run: ") for row in record["totals"]))

    def test_asapquery_has_a_record_of_its_own(self):
        not_run = {"NotRun": {"error": "the server did not start"}}
        result = {"scope": "r", "settings": {}, "requests": 3,
                  "reference": {"system": VICTORIAMETRICS, "summary": summary(3)}, "arms": {},
                  "asapquery": {"system": "ASAPQuery", "planning": {"q1": "planned", "q2": "no config"},
                                "summary": not_run, "destinations": {"q1": {"asap": 3}}}}
        record, = scheduled_records.records_of("w", result, "now")
        self.assertEqual((record["arm"], record["not_planned"], record["destinations"]),
                         ("asapquery", 1, {"q1": {"asap": 3}}))
        self.assertEqual([row["system"] for row in record["totals"]], [VICTORIAMETRICS, "ASAPQuery"])
        self.assertTrue(record["totals"][1]["stopped_because"].startswith("did not run: "))

    def test_each_part_has_its_own_latency_and_write_rows(self):
        def ran(requests):
            group = {"class": "rule", "kind": "instant", "requests": requests, "answered": requests, "failed": 0,
                     "wall_ms_median": 1, "wall_ms_p90": 2, "wall_ms_p99": 3, "wall_ms_max": 4}
            writes = {"writes": 1, "samples": 10, "wall_ns": 1e9}
            return {"requests": requests, "answered": requests, "failed": 0, "wall_seconds": 1.0,
                    "samples_not_written": 0, "by_class_and_kind": [group],
                    "writes_before_first_request": writes, "writes_after_first_request": writes}

        parts = [ran(2), {"NotRun": {"error": "the plan was refused"}}, ran(5)]
        result = {"scope": "r", "settings": {}, "requests": 8, "reference": {"system": VICTORIAMETRICS, "summary": ran(8)},
                  "arms": {"noraw-eps0.01": {"planning": {}, "not_planned": 0,
                                             "candidate": {"system": BACKEND, "summary": None, "parts": parts}}}}
        record, = scheduled_records.records_of("w", result, "now")
        self.assertEqual([(row["system"], row["requests"]) for row in record["latency"]],
                         [(VICTORIAMETRICS, 8), (f"{BACKEND} part 1", 2), (f"{BACKEND} part 3", 5)])
        self.assertEqual([row["system"] for row in record["writes"]],
                         [VICTORIAMETRICS] * 2 + [f"{BACKEND} part 1"] * 2 +
                         [f"{BACKEND} part 3"] * 2)
        self.assertEqual(record["totals"][2], {"system": f"{BACKEND} part 2",
                                               "stopped_because": "did not run: the plan was refused"})

    def test_network_rows_carry_each_interface_and_the_harness_bytes(self):
        writes = {"writes": 1, "samples": 10, "wall_ns": 1e9, "sent_bytes": 400, "received_bytes": 0}
        summary = {"requests": 2, "answered": 2, "failed": 0, "wall_seconds": 2.0, "samples_not_written": 0,
                   "by_class_and_kind": [], "writes_before_first_request": writes,
                   "writes_after_first_request": {"writes": 0, "samples": 0, "wall_ns": 0},
                   "request_bytes": {"sent_bytes": 100, "received_bytes": 300},
                   "network": [{"machine": "a", "interface": "eth1", "received_bytes": 10, "sent_bytes": 20,
                                "seconds": 2.0, "received_bytes_per_second": 5.0, "sent_bytes_per_second": 10.0}]}
        result = {"scope": "r", "settings": {}, "requests": 2, "reference": {"system": VICTORIAMETRICS, "summary": summary},
                  "arms": {"noraw-eps0.01": {"planning": {}, "not_planned": 0,
                                             "candidate": {"system": BACKEND, "summary": None, "parts": None}}}}
        record, = scheduled_records.records_of("w", result, "now")
        rows = [(r["machine"], r["interface"], r["received_bytes"], r["sent_bytes"], r["sent_bytes_per_second"])
                for r in record["network"]]
        self.assertEqual(rows, [("a", "eth1", 10, 20, 10.0), ("harness", "query requests", 300, 100, 50.0),
                                ("harness", "writes before first request", 0, 400, 200.0)])


class SavedComparisonsTest(unittest.TestCase):
    def test_a_run_directory_gives_one_record_per_compared_arm_against_its_truth_arm(self):
        with tempfile.TemporaryDirectory() as run:
            write(os.path.join(run, "comparison.json"),
                  {"name": "replay", "measurement": "periodic-queries", "workloads": ["w.json"], "speed": 10.0,
                   "schedule": {"senders": 1}, "truth": "victoriametrics/single-node",
                   "arms": [{"system": "systems/victoriametrics.yaml", "arm": "single-node"},
                            {"system": "systems/victoriametrics-cluster.yaml", "arm": "cluster"},
                            {"system": "systems/asapquery-backend.yaml", "arm": "noraw"}]})
            write(os.path.join(run, "schedules", "w.json"), {"requests": 3})
            write(os.path.join(run, "results", "victoriametrics", "w__single-node.scheduled.json"), summary(3))
            write(os.path.join(run, "results", "victoriametrics", "w__single-node.cell.json"), {"outcome": "Ran"})
            write(os.path.join(run, "results", "victoriametrics", "w__cluster.scheduled.json"), summary(3))
            write(os.path.join(run, "results", "victoriametrics", "w__cluster.cell.json"), {"outcome": "Ran"})
            write(os.path.join(run, "results", "asapquery-backend", "w__noraw.cell.json"),
                  {"outcome": {"NoPlan": {"reason": "no plan"}}})
            write(os.path.join(run, "start-plans", "noraw", "w.no-plan.json"), {"reason": "no plan"})
            write(os.path.join(run, "scheduled-comparisons", "w__victoriametrics__cluster.comparison.json"),
                  {"overall": {**agreement(3), "compared": 1, "reference_before_data_written": 2,
                               "candidate_before_data_written": 1}, "without_window_before_data": agreement(3),
                   "by_class_and_kind": {"rule instant": agreement(3)}, "failures": {}})
            cluster, backend = scheduled_records.saved_records(run)
        self.assertEqual((cluster["workload"], cluster["scope"], cluster["arm"]),
                         ("replay", "w", "victoriametrics/cluster"))
        self.assertEqual((cluster["requests"], cluster["settings"]), (3, {"speed": 10.0, "senders": 1}))
        self.assertEqual([row["system"] for row in cluster["totals"]],
                         ["victoriametrics/single-node", "victoriametrics/cluster"])
        self.assertEqual([row["group"] for row in cluster["agreement"]],
                         ["all", "windows inside the data", "rule instant"])
        early = ("compared", "reference_before_data_written", "candidate_before_data_written")
        self.assertEqual([tuple(row[name] for name in early) for row in cluster["agreement"]],
                         [(1, 2, 1), (3, 0, 0), (3, 0, 0)])  # the last two were saved without these counts
        self.assertEqual(backend["planning"], {"planned": False, "why": "no plan"})
        self.assertEqual(backend["agreement"], [])
        self.assertEqual(backend["totals"][1], {"system": "asapquery-backend/noraw",
                                                "stopped_because": "did not run: no plan"})

    def test_a_scope_result_gives_the_records_the_scheduled_runner_wrote(self):
        result = {"scope": "r", "workload": {"name": "w-r"}, "settings": {}, "requests": 3,
                  "reference": {"system": VICTORIAMETRICS, "summary": summary(3)},
                  "arms": {"noraw-eps0.01": {"planning": {"planned": True}, "not_planned": 0,
                                             "candidate": {"system": BACKEND, "summary": summary(3), "parts": None},
                                             "comparison": {"overall": agreement(3),
                                                            "without_window_before_data": agreement(3),
                                                            "by_class_and_kind": {}, "failures": {}}}}}
        with tempfile.TemporaryDirectory() as root:
            path = os.path.join(root, "w-r", "scope-result.json")
            write(path, result)
            os.utime(path, (0, 0))
            data = os.path.join(root, "data")
            with mock.patch("sys.stderr"):
                scheduled_records.main([os.path.dirname(path), "--grafana-data", data])
                scheduled_records.main([path, "--grafana-data", data])
            with open(os.path.join(data, "scheduled", "records.json")) as f:
                record, = json.load(f)
        self.assertEqual(record, scheduled_records.records_of("w", result, "1970-01-01T00:00:00Z")[0])
        self.assertEqual((record["workload"], record["run_id"]), ("w", "w-r-noraw-eps0.01-1970-01-01T00:00:00Z"))


if __name__ == "__main__":
    unittest.main()
