#!/usr/bin/env python3

import argparse
import json
import os
import tempfile
import unittest
from unittest import mock

import run_scheduled_on_systems as scheduled

SPEC = {"name": "w", "start_ms": 0, "duration_ms": 10_000,
        "data_files": [{"path": "a.jsonl", "region": "r"}],
        "schedules": [{"name": "r", "queries": "q.jsonl", "requests": "s.jsonl"}]}


def arguments(directory):
    return argparse.Namespace(filter={}, arm=["noraw-eps0.01"], describe="derived", raw_out=directory,
                              data=directory, keep_data=True, approxbench="approxbench", data_root=directory,
                              written_through="send-time", reference_requests=None,
                              query_data_age_bounds_ms=None)


class RunScopeTest(unittest.TestCase):
    def run_scope(self, parts, not_planned, skipped, spec=SPEC, **settings):
        with tempfile.TemporaryDirectory() as directory:
            facts = os.path.join(directory, "facts.json")
            scheduled.write_json(facts, {"metrics": []})
            backend_workloads, compares, references = [], [], []

            def run(cmd, env=None, capture=False):
                if "describe-schedule" in cmd:
                    out = cmd[cmd.index("--out") + 1]
                    scheduled.write_json(out, {"queries": [], "requests": 3, "first_send_ms": 0,
                                               "last_send_ms": 0})
                    return None
                if "compare-scheduled" in cmd:
                    candidates = [cmd[i + 1] for i, word in enumerate(cmd) if word == "--candidate"]
                    not_answered = None
                    if "--not-answered" in cmd:
                        with open(cmd[cmd.index("--not-answered") + 1]) as f:
                            not_answered = json.load(f)
                    compares.append((candidates, not_answered))
                    references.append(cmd[cmd.index("--reference") + 1])
                return "{}"

            def run_engine(args, engine, server, flags, workload, path, env):
                if engine == "asapquery-backend":
                    backend_workloads.append(workload)
                return os.path.join(directory, engine), {"requests": 1}

            server = mock.Mock(cgroup_directory=None)
            with mock.patch.object(scheduled, "prepare", return_value=(facts, {}, None)), \
                    mock.patch.object(scheduled, "run", side_effect=run), \
                    mock.patch.object(scheduled, "run_engine", side_effect=run_engine), \
                    mock.patch.object(scheduled, "loopback_only"), \
                    mock.patch.object(scheduled, "settings_of", return_value={}), \
                    mock.patch.object(scheduled, "records_of", return_value=[]), \
                    mock.patch.object(scheduled, "append_records"), \
                    mock.patch.object(scheduled, "planner_workload", return_value=({}, {}, skipped, ["q1"])), \
                    mock.patch.object(scheduled, "plan_with_fallback", return_value=(parts, not_planned, [])), \
                    mock.patch.object(scheduled.systems, "start_victoriametrics",
                                      return_value=(server, [], directory)), \
                    mock.patch.object(scheduled.systems, "start_backend", return_value=(server, [], directory)):
                args = arguments(directory)
                vars(args).update(settings)
                scheduled.run_scope(args, spec, spec["schedules"][0], {})
            self.references = [os.path.basename(r) for r in references]
            return backend_workloads, compares

    def test_one_part_with_unplanned_queries_sends_only_the_planned_ones(self):
        workloads, compares = self.run_scope([("plan.json", ["q1"])], {"q2": "too hard"},
                                             {"names": "a label request, not a query the planner plans"})
        self.assertEqual(len(workloads), 1)
        self.assertEqual(workloads[0]["name"], "w-r")
        self.assertEqual(workloads[0]["schedule"]["filter"]["queries"], ["q1"])
        (candidates, not_answered), = compares
        self.assertEqual(len(candidates), 1)
        self.assertEqual(sorted(not_answered), ["names", "q2"])
        self.assertTrue(all(why.startswith("not planned: ") for why in not_answered.values()))

    def test_one_part_with_every_query_planned_sends_the_whole_schedule(self):
        workloads, compares = self.run_scope([("plan.json", ["q1"])], {}, {})
        self.assertNotIn("filter", workloads[0]["schedule"])
        self.assertEqual([not_answered for _, not_answered in compares], [None])

    def test_several_parts_each_send_their_own_queries(self):
        workloads, compares = self.run_scope([("a.json", ["q1"]), ("b.json", ["q2"])], {}, {})
        self.assertEqual([w["name"] for w in workloads], ["w-r-part001", "w-r-part002"])
        self.assertEqual([w["schedule"]["filter"]["queries"] for w in workloads], [["q1"], ["q2"]])
        (candidates, not_answered), = compares
        self.assertEqual(len(candidates), 2)
        self.assertEqual(not_answered, {})

    def test_a_query_schedule_file_is_split_by_query_like_queries_and_requests_files(self):
        spec = {**SPEC, "schedules": [{"name": "r", "query_schedule": "s.yaml", "filter": {"classes": ["rule"]}}]}
        workloads, _ = self.run_scope([("a.json", ["q1"]), ("b.json", ["q2"])], {}, {}, spec=spec)
        self.assertEqual([w["schedule"] for w in workloads],
                         [{"query_schedule": "s.yaml", "filter": {"classes": ["rule"], "queries": [q]}}
                          for q in ("q1", "q2")])

    def test_a_given_reference_is_what_both_systems_are_compared_against(self):
        workloads, compares = self.run_scope([("plan.json", ["q1"])], {}, {}, reference_requests="truth.jsonl.zst")
        self.assertEqual(self.references, ["truth.jsonl.zst", "truth.jsonl.zst"])
        self.assertEqual([[os.path.basename(c) for c in candidates] for candidates, _ in compares],
                         [["victoriametrics.requests.jsonl.zst"], ["asapquery-backend.requests.jsonl.zst"]])

    def test_without_a_given_reference_victoriametrics_is_the_reference(self):
        self.run_scope([("plan.json", ["q1"])], {}, {})
        self.assertEqual(self.references, ["victoriametrics.requests.jsonl.zst"])


class ScheduledFlagsTest(unittest.TestCase):
    def flags(self, **given):
        settings = dict(written_through="send-time", written_through_lag_ms=0, senders=4,
                        idle_check_interval_ms=1000, speed=None, request_timeout_seconds=None,
                        harness_late_limit_ms=None, flush_each_write=None, write_batch_samples=None,
                        write_flush_interval_ms=None, write_connections=None)
        settings.update(given)
        return [str(flag) for flag in scheduled.scheduled_flags(argparse.Namespace(**settings))]

    def test_write_settings_are_passed_only_when_given(self):
        self.assertFalse(any(flag.startswith("--write-") or flag == "--flush-each-write" for flag in self.flags()))
        flags = self.flags(flush_each_write="false", write_batch_samples=10000, write_flush_interval_ms=1000,
                           write_connections=8)
        self.assertEqual(flags[-8:], ["--flush-each-write", "false", "--write-batch-samples", "10000",
                                      "--write-flush-interval-ms", "1000", "--write-connections", "8"])


class RecordsTest(unittest.TestCase):
    def test_a_system_that_did_not_run_is_a_row_not_a_crash(self):
        not_run = {"NotRun": {"error": "the server did not start"}}
        result = {"scope": "r", "settings": {}, "requests": 3, "reference": {"summary": not_run},
                  "arms": {"noraw-eps0.01": {"planning": {}, "not_planned": 0,
                                             "candidate": {"summary": not_run, "parts": None}}}}
        record, = scheduled.records_of({"name": "w"}, result, "now")
        self.assertEqual((record["latency"], record["writes"]), ([], []))
        self.assertEqual([row["system"] for row in record["totals"]],
                         [scheduled.systems.VICTORIAMETRICS, scheduled.systems.BACKEND])
        self.assertTrue(all(row["stopped_because"].startswith("did not run: ") for row in record["totals"]))


class PredictabilityTest(unittest.TestCase):
    def test_only_the_declared_classes_are_ad_hoc(self):
        self.assertEqual(scheduled.predictability(["manual"], ["manual"]), "ad_hoc")
        self.assertEqual(scheduled.predictability(["manual", "rule"], ["manual"]),
                         {"predictable": {"known_at": None}})
        self.assertEqual(scheduled.predictability(["adhoc"], []), {"predictable": {"known_at": None}})


if __name__ == "__main__":
    unittest.main()
