#!/usr/bin/env python3

import argparse
import contextlib
import io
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
    return argparse.Namespace(filter={}, arm=["noraw-eps0.01"], describe="derived", runs_root=directory,
                              grafana_data=directory, keep_data=True, approxbench="approxbench", data_root=directory,
                              written_through="send-time", reference_requests=None,
                              query_data_age_bounds_ms=None, victoriametrics_deployment=None,
                              reuse_victoriametrics_run=False, asapquery_dir=None)


class RunScopeTest(unittest.TestCase):
    def run_scope(self, parts, not_planned, skipped, spec=SPEC, described=None, engine_results=None,
                  start_backend=None, start_victoriametrics=None, **settings):
        with tempfile.TemporaryDirectory() as directory:
            facts = os.path.join(directory, "facts.json")
            scheduled.write_json(facts, {"metrics": []})
            backend_workloads, compares, references = [], [], []

            def run(cmd, env=None, capture=False):
                if "describe-schedule" in cmd:
                    out = cmd[cmd.index("--output") + 1]
                    scheduled.write_json(out, described or {"queries": [], "requests": 3, "first_send_ms": 0,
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

            self.engine_flags = []

            def run_engine(args, engine, server, flags, workload, path, env):
                self.engine_flags.append((engine, flags))
                if engine == "asapquery-backend":
                    backend_workloads.append(workload)
                    if workload["name"] in (engine_results or {}):
                        return engine_results[workload["name"]]
                return os.path.join(directory, engine), {"requests": 1}

            server = mock.Mock(cgroup_directory=None)
            appended = mock.Mock()
            with mock.patch.object(scheduled, "prepare", return_value=(facts, {}, None)), \
                    mock.patch.object(scheduled, "run", side_effect=run), \
                    mock.patch.object(scheduled, "run_engine", side_effect=run_engine), \
                    mock.patch.object(scheduled, "loopback_only"), \
                    mock.patch.object(scheduled, "settings_of", return_value={}), \
                    mock.patch.object(scheduled, "records_of", return_value=[]), \
                    mock.patch.object(scheduled, "append_records", appended), \
                    mock.patch.object(scheduled, "planner_workload", return_value=({}, {}, skipped, ["q1"])), \
                    mock.patch.object(scheduled, "plan_with_fallback", return_value=(parts, not_planned, [])), \
                    mock.patch.object(scheduled.systems, "start_victoriametrics",
                                      side_effect=start_victoriametrics, return_value=(server, [], directory)), \
                    mock.patch.object(scheduled.systems, "start_backend", side_effect=start_backend,
                                      return_value=(server, [], directory)), \
                    mock.patch.object(scheduled.asapquery_system, "plan",
                                      return_value=("planned", {"q1": "planned"})), \
                    mock.patch.object(scheduled.asapquery_system, "start", return_value=(server, [], directory)), \
                    mock.patch.object(scheduled.asapquery_system, "destinations", return_value={"q1": {"asap": 1}}):
                args = arguments(directory)
                vars(args).update(settings)
                self.result = scheduled.run_scope(args, spec, spec["schedules"][0], {})
                self.result_written = os.path.exists(os.path.join(directory, "w-r", "scope-result.json"))
            self.records_appended = appended.call_count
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

    def test_a_filtered_run_keeps_the_data_its_earliest_read_needs(self):
        spec = {**SPEC, "schedules": [{**SPEC["schedules"][0], "filter": {"classes": ["rule"]}}]}
        described = {"requests": 3, "first_send_ms": 5000, "last_send_ms": 8500,
                     "queries": [{"id": "q1", "evaluation_times_ms": [5000, 8000], "earliest_read_ms": 3000},
                                 {"id": "q2", "evaluation_times_ms": [6000], "earliest_read_ms": 4000}]}
        workloads, _ = self.run_scope([("plan.json", ["q1", "q2"])], {}, {}, spec=spec, described=described)
        self.assertEqual((workloads[0]["start_ms"], workloads[0]["duration_ms"]), (2999, 5501))

    def test_a_part_that_did_not_run_marks_its_queries_not_sent(self):
        not_run = {"NotRun": {"error": "the plan was refused"}}
        _, compares = self.run_scope([("a.json", ["q1"]), ("b.json", ["q2", "q3"])], {}, {},
                                     engine_results={"w-r-part002": (None, not_run)})
        (candidates, not_answered), = compares
        self.assertEqual(len(candidates), 1)
        self.assertEqual(not_answered, {q: "not sent: part 2 did not run: the plan was refused" for q in ("q2", "q3")})
        self.assertEqual(self.result["arms"]["noraw-eps0.01"]["candidate"]["parts"][1], not_run)

    def test_a_backend_part_that_fails_to_start_is_recorded_and_the_others_still_run(self):
        started = []

        def start_backend(args, workdir, name, workload, plan, raw_store=False):
            started.append(name)
            if len(started) == 1:
                raise RuntimeError("the data plane exited")
            return mock.Mock(cgroup_directory=None), [], workdir

        workloads, compares = self.run_scope([("a.json", ["q1"]), ("b.json", ["q2"])], {}, {},
                                             start_backend=start_backend)
        self.assertEqual([w["name"] for w in workloads], ["w-r-part002"])
        parts = self.result["arms"]["noraw-eps0.01"]["candidate"]["parts"]
        self.assertEqual(parts[0], {"NotRun": {"error": "asapquery-backend did not start: the data plane exited"}})
        (candidates, not_answered), = compares
        self.assertEqual(len(candidates), 1)
        self.assertEqual(not_answered["q1"],
                         "not sent: part 1 did not run: asapquery-backend did not start: the data plane exited")
        self.assertTrue(self.result_written)
        self.assertEqual(self.records_appended, 1)

    def test_a_reference_that_fails_to_start_is_recorded_and_the_results_still_written(self):
        workloads, compares = self.run_scope([("plan.json", ["q1"])], {}, {},
                                             start_victoriametrics=RuntimeError("no such binary"))
        self.assertEqual(self.result["reference"]["summary"],
                         {"NotRun": {"error": "victoriametrics did not start: no such binary"}})
        self.assertEqual(len(workloads), 1)
        self.assertEqual(compares, [])
        self.assertTrue(self.result_written)
        self.assertEqual(self.records_appended, 1)


    def test_a_cluster_answers_the_reference_and_the_backend_arms_are_recorded_as_not_run(self):
        started = mock.Mock(side_effect=AssertionError("no single-node server on a cluster"))
        workloads, compares = self.run_scope([("plan.json", ["q1"])], {}, {}, start_victoriametrics=started,
                                             victoriametrics_deployment="cluster.json")
        self.assertEqual(workloads, [])
        self.assertEqual(self.engine_flags, [("victoriametrics", ["--victoriametrics-deployment", "cluster.json",
                                                                  "--victoriametrics-scope", "r"])])
        arm = self.result["arms"]["noraw-eps0.01"]
        self.assertEqual(arm["candidate"]["summary"],
                         {"NotRun": {"reason": "ASAPQuery-backend has no distributed mode"}})
        self.assertFalse(arm["planning"]["planned"])
        self.assertEqual(self.result["reference"]["summary"], {"requests": 1})
        self.assertTrue(self.result_written)
        self.assertEqual(self.records_appended, 1)
        record, = scheduled.records_of({"name": "w"}, {**self.result, "reference": {"summary": None}}, "now")
        self.assertEqual(record["totals"][1]["stopped_because"],
                         "did not run: ASAPQuery-backend has no distributed mode")


    def test_asapquery_runs_after_the_reference_and_is_compared_against_it(self):
        workloads, compares = self.run_scope([], {}, {}, arm=[], asapquery_dir="asapquery")
        self.assertEqual(workloads, [])
        self.assertEqual([engine for engine, _ in self.engine_flags], ["victoriametrics", "asapquery"])
        self.assertEqual(self.references, ["victoriametrics.requests.jsonl.zst"])
        self.assertEqual([[os.path.basename(c) for c in candidates] for candidates, _ in compares],
                         [["asapquery.requests.jsonl.zst"]])
        self.assertEqual(self.result["asapquery"]["summary"], {"requests": 1})
        self.assertEqual(self.result["asapquery"]["planning"], {"q1": "planned"})
        self.assertEqual(self.result["asapquery"]["destinations"], {"q1": {"asap": 1}})

    def test_a_saved_victoriametrics_run_is_reused_when_asked(self):
        saved = ("saved", {"requests": 7})
        with mock.patch.object(scheduled, "saved_victoriametrics_run", return_value=saved):
            self.run_scope([("plan.json", ["q1"])], {}, {}, reuse_victoriametrics_run=True,
                           start_victoriametrics=AssertionError("VictoriaMetrics ran again"))
        self.assertEqual([engine for engine, _ in self.engine_flags], ["asapquery-backend"])
        self.assertEqual(self.result["reference"]["summary"], {"requests": 7})
        self.assertEqual(self.references, ["saved.requests.jsonl.zst"])


class PartsTest(unittest.TestCase):
    def test_parts_are_merged_into_one_plan_when_a_merge_script_is_given(self):
        args = argparse.Namespace(probe_parallel=1, probe_timeout=1, part_size=1, merge_plans_script="merge_plans.py")

        def plan(args, arm, workload, workdir, name=None, timeout=None):
            planned = name is not None and ("-q" in name or "-part" in name)
            return (f"{name}.json", {"planned": True}) if planned else (None, {"planned": False, "why": "slow"})

        workload = {"query_workload": {"repeating_queries": [{"query": "a"}, {"query": "b"}]}}
        with tempfile.TemporaryDirectory() as d, mock.patch.object(scheduled, "plan", side_effect=plan), \
                mock.patch.object(scheduled, "run") as merged:
            parts, unsupported, attempts = scheduled.plan_with_fallback(args, "arm", workload, ["q1", "q2"], d)
            merged_plan = os.path.join(d, "arm-merged-plan.json")
        self.assertEqual(parts, [(merged_plan, ["q1", "q2"])])
        self.assertEqual(unsupported, {})
        self.assertEqual(merged.call_args.args[0][1:], ["merge_plans.py", merged_plan,
                                                         "arm-part001.json", "arm-part002.json"])
        self.assertEqual(attempts[-1], {"merged_parts": 2, "queries": 2})


class ScheduledArgumentsTest(unittest.TestCase):
    def test_victoriametrics_flags_are_refused_with_a_cluster(self):
        stderr = io.StringIO()
        with self.assertRaises(SystemExit), contextlib.redirect_stderr(stderr):
            scheduled.main(["--spec", "s.json", "--data-root", "d", "--victoriametrics-deployment", "c.json",
                            "--victoriametrics-flag=-search.maxQueryDuration=10m"])
        self.assertIn("layout file's flag lines", stderr.getvalue())


class ScheduledFlagsTest(unittest.TestCase):
    def flags(self, **given):
        settings = dict(written_through="send-time", written_through_lag_ms=0, senders=4,
                        idle_check_interval_ms=1000, speed=None, request_timeout_seconds=None,
                        harness_late_limit_ms=None, flush_each_write=None, write_batch_samples=None,
                        write_flush_interval_ms=None, write_connections=None, network_interface=[])
        settings.update(given)
        return [str(flag) for flag in scheduled.scheduled_flags(argparse.Namespace(**settings))]

    def test_write_settings_are_passed_only_when_given(self):
        self.assertFalse(any(flag.startswith("--write-") or flag == "--flush-each-write" for flag in self.flags()))
        flags = self.flags(flush_each_write="false", write_batch_samples=10000, write_flush_interval_ms=1000,
                           write_connections=8)
        self.assertEqual(flags[-8:], ["--flush-each-write", "false", "--write-batch-samples", "10000",
                                      "--write-flush-interval-ms", "1000", "--write-connections", "8"])

    def test_each_network_interface_is_passed(self):
        self.assertNotIn("--network-interface", self.flags())
        self.assertEqual(self.flags(network_interface=["lo", "eth1"])[-4:],
                         ["--network-interface", "lo", "--network-interface", "eth1"])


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


    def test_each_part_has_its_own_latency_and_write_rows(self):
        def ran(requests):
            group = {"class": "rule", "kind": "instant", "requests": requests, "answered": requests, "failed": 0,
                     "wall_ms_median": 1, "wall_ms_p90": 2, "wall_ms_p99": 3, "wall_ms_max": 4}
            writes = {"writes": 1, "samples": 10, "wall_ns": 1e9}
            return {"requests": requests, "answered": requests, "failed": 0, "wall_seconds": 1.0,
                    "samples_not_written": 0, "by_class_and_kind": [group],
                    "writes_before_first_request": writes, "writes_after_first_request": writes}

        parts = [ran(2), {"NotRun": {"error": "the plan was refused"}}, ran(5)]
        result = {"scope": "r", "settings": {}, "requests": 8, "reference": {"summary": ran(8)},
                  "arms": {"noraw-eps0.01": {"planning": {}, "not_planned": 0,
                                             "candidate": {"summary": None, "parts": parts}}}}
        record, = scheduled.records_of({"name": "w"}, result, "now")
        backend = scheduled.systems.BACKEND
        self.assertEqual([(row["system"], row["requests"]) for row in record["latency"]],
                         [(scheduled.systems.VICTORIAMETRICS, 8), (f"{backend} part 1", 2), (f"{backend} part 3", 5)])
        self.assertEqual([row["system"] for row in record["writes"]],
                         [scheduled.systems.VICTORIAMETRICS] * 2 + [f"{backend} part 1"] * 2 +
                         [f"{backend} part 3"] * 2)
        self.assertEqual(record["totals"][2], {"system": f"{backend} part 2",
                                               "stopped_because": "did not run: the plan was refused"})


    def test_asapquery_has_a_record_of_its_own(self):
        not_run = {"NotRun": {"error": "the server did not start"}}
        result = {"scope": "r", "settings": {}, "requests": 3, "reference": {"summary": not_run}, "arms": {},
                  "asapquery": {"system": scheduled.ASAPQUERY, "summary": not_run}}
        record, = scheduled.records_of({"name": "w"}, result, "now")
        self.assertEqual(record["arm"], "asapquery")
        self.assertEqual([row["system"] for row in record["totals"]],
                         [scheduled.systems.VICTORIAMETRICS, scheduled.ASAPQUERY])

    def test_network_rows_carry_each_interface_and_the_harness_bytes(self):
        writes = {"writes": 1, "samples": 10, "wall_ns": 1e9, "sent_bytes": 400, "received_bytes": 0}
        summary = {"requests": 2, "answered": 2, "failed": 0, "wall_seconds": 2.0, "samples_not_written": 0,
                   "by_class_and_kind": [], "writes_before_first_request": writes,
                   "writes_after_first_request": {"writes": 0, "samples": 0, "wall_ns": 0},
                   "request_bytes": {"sent_bytes": 100, "received_bytes": 300},
                   "network": [{"machine": "a", "interface": "eth1", "received_bytes": 10, "sent_bytes": 20,
                                "seconds": 2.0, "received_bytes_per_second": 5.0, "sent_bytes_per_second": 10.0}]}
        result = {"scope": "r", "settings": {}, "requests": 2, "reference": {"summary": summary},
                  "arms": {"noraw-eps0.01": {"planning": {}, "not_planned": 0,
                                             "candidate": {"summary": None, "parts": None}}}}
        record, = scheduled.records_of({"name": "w"}, result, "now")
        rows = [(r["machine"], r["interface"], r["received_bytes"], r["sent_bytes"], r["sent_bytes_per_second"])
                for r in record["network"]]
        self.assertEqual(rows, [("a", "eth1", 10, 20, 10.0), ("harness", "query requests", 300, 100, 50.0),
                                ("harness", "writes before first request", 0, 400, 200.0)])


class PredictabilityTest(unittest.TestCase):
    def test_only_the_declared_classes_are_ad_hoc(self):
        self.assertEqual(scheduled.predictability(["manual"], ["manual"]), "ad_hoc")
        self.assertEqual(scheduled.predictability(["manual", "rule"], ["manual"]),
                         {"predictable": {"known_at": None}})
        self.assertEqual(scheduled.predictability(["adhoc"], []), {"predictable": {"known_at": None}})


if __name__ == "__main__":
    unittest.main()
