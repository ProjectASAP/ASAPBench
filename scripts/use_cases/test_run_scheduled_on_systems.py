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
                              grafana_data=directory, keep_data=True, asapbench="asapbench", data_root=directory,
                              written_through="send-time", reference_requests=None,
                              query_data_age_bounds_ms=None, series_missing_points=None,
                              victoriametrics_flag=[], backend_dir="/b",
                              reuse_victoriametrics_run=False, asapquery=None,
                              system_files={"victoriametrics": scheduled.systems.SYSTEM_FILES["victoriametrics"]})


class Started:
    def __init__(self, reach=None, state_directory="/state"):
        self.record = {"reach": reach or {"url": "http://127.0.0.1:18428"}, "state_directory": state_directory,
                       "version": {"commit": "c"}}
        self.stopped = False

    def data_directory(self):
        return None

    def stop(self):
        self.stopped = True


class RunScopeTest(unittest.TestCase):
    def run_scope(self, parts, not_planned, skipped, spec=SPEC, described=None, engine_results=None,
                  start_backend=None, start_system=None, **settings):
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

            def run_engine(args, engine, flags, workload, path, env):
                self.engine_flags.append((engine, flags))
                if engine == "asapquery-backend":
                    backend_workloads.append(workload)
                    if workload["name"] in (engine_results or {}):
                        return engine_results[workload["name"]]
                return os.path.join(directory, engine), {"requests": 1}

            self.started = []

            def started(*a, **k):
                self.started.append(Started())
                return self.started[-1]

            appended = mock.Mock()
            with mock.patch.object(scheduled, "prepare", return_value=(facts, {}, None)), \
                    mock.patch.object(scheduled, "run", side_effect=run), \
                    mock.patch.object(scheduled, "run_engine", side_effect=run_engine), \
                    mock.patch.object(scheduled, "settings_of", return_value={}), \
                    mock.patch.object(scheduled.scheduled_records, "scope_result_records", return_value=[]), \
                    mock.patch.object(scheduled.scheduled_records, "append_records", appended), \
                    mock.patch.object(scheduled, "planner_workload", return_value=({}, {}, skipped, ["q1"])), \
                    mock.patch.object(scheduled, "plan_with_fallback", return_value=(parts, not_planned, [])), \
                    mock.patch.object(scheduled.systems, "start_system", side_effect=start_system or started), \
                    mock.patch.object(scheduled.systems, "start_backend", side_effect=start_backend or started):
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
        self.assertEqual([server.stopped for server in self.started], [True, True])
        self.assertEqual(self.engine_flags, [("victoriametrics", []), ("asapquery-backend", [])])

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

        def start_backend(args, workload, plan):
            started.append(plan)
            if len(started) == 1:
                raise RuntimeError("the data plane exited")
            return Started()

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
                                             start_system=RuntimeError("no such binary"))
        self.assertEqual(self.result["reference"]["summary"],
                         {"NotRun": {"error": "victoriametrics did not start: no such binary"}})
        self.assertEqual(len(workloads), 1)
        self.assertEqual(compares, [])
        self.assertTrue(self.result_written)
        self.assertEqual(self.records_appended, 1)


    def test_a_cluster_answers_the_reference_and_the_backend_arms_are_recorded_as_not_run(self):
        cluster = Started({"deployment": "/state/cluster.json"})
        workloads, compares = self.run_scope([("plan.json", ["q1"])], {}, {}, start_system=lambda *a: cluster)
        self.assertEqual(workloads, [])
        self.assertEqual(self.engine_flags, [("victoriametrics", ["--victoriametrics-scope", "r"])])
        self.assertTrue(cluster.stopped)
        self.assertEqual(self.result["settings"]["victoriametrics_deployment"], "/state/cluster.json")
        arm = self.result["arms"]["noraw-eps0.01"]
        self.assertEqual(arm["candidate"]["summary"],
                         {"NotRun": {"reason": "ASAPQuery-backend has no distributed mode"}})
        self.assertFalse(arm["planning"]["planned"])
        self.assertEqual(self.result["reference"]["summary"], {"requests": 1})
        self.assertTrue(self.result_written)
        self.assertEqual(self.records_appended, 1)
        record, = scheduled.scheduled_records.records_of(
            "w", {**self.result, "reference": {"system": "VictoriaMetrics", "summary": None}}, "now")
        self.assertEqual(record["totals"][1]["stopped_because"],
                         "did not run: ASAPQuery-backend has no distributed mode")


    def test_a_saved_victoriametrics_run_is_reused_when_asked(self):
        saved = (("saved", {"requests": 7}),
                 {"settings": {}, "reference": {"system": "VictoriaMetrics", "system_file_sha256": "x"}})
        with mock.patch.object(scheduled, "saved_victoriametrics_run", return_value=saved):
            self.run_scope([("plan.json", ["q1"])], {}, {}, reuse_victoriametrics_run=True,
                           start_system=AssertionError("VictoriaMetrics ran again"))
        self.assertEqual([engine for engine, _ in self.engine_flags], ["asapquery-backend"])
        self.assertEqual(self.result["reference"]["summary"], {"requests": 7})
        self.assertEqual(self.result["reference"]["system_file_sha256"], "x")
        self.assertTrue(self.result["reference"]["reused"].endswith("victoriametrics-run"))
        self.assertEqual(self.references, ["saved.requests.jsonl.zst"])

    def test_asapquery_is_planned_started_from_its_system_file_and_compared_against_the_reference(self):
        with tempfile.TemporaryDirectory() as state:
            os.makedirs(os.path.join(state, "output"))
            with mock.patch.object(scheduled.asapquery_system, "plan",
                                   return_value=("planned", {"q1": "planned"})) as plan, \
                    mock.patch.object(scheduled.asapquery_system, "destinations",
                                      return_value={"q1": {"asap": 1}}) as destinations, \
                    mock.patch.object(scheduled.systems, "system_bench", return_value="/install") as install:
                workloads, compares = self.run_scope([], {}, {}, arm=[], asapquery="asapquery.yaml",
                                                     start_system=lambda *a: Started(state_directory=state))
        self.assertEqual(workloads, [])
        self.assertEqual([engine for engine, _ in self.engine_flags], ["victoriametrics", "asapquery"])
        self.assertEqual(install.call_args.args[1:], ("install", "asapquery"))
        self.assertEqual(plan.call_args.args[0].asapquery_planner, "/install/target/release/asap-planner")
        self.assertEqual(destinations.call_args.args[0], os.path.join(state, "output"))
        self.assertEqual(self.references, ["victoriametrics.requests.jsonl.zst"])
        self.assertEqual([[os.path.basename(c) for c in candidates] for candidates, _ in compares],
                         [["asapquery.requests.jsonl.zst"]])
        asapquery = self.result["asapquery"]
        self.assertEqual((asapquery["summary"], asapquery["planning"], asapquery["destinations"],
                          asapquery["version"]), ({"requests": 1}, {"q1": "planned"}, {"q1": {"asap": 1}},
                                                  {"commit": "c"}))

    def test_asapquery_whose_planner_fails_is_recorded_as_not_run(self):
        with mock.patch.object(scheduled.asapquery_system, "plan", side_effect=RuntimeError("refused")), \
                mock.patch.object(scheduled.systems, "system_bench", return_value="/install"):
            self.run_scope([], {}, {}, arm=[], asapquery="asapquery.yaml")
        self.assertEqual([engine for engine, _ in self.engine_flags], ["victoriametrics"])
        self.assertEqual(self.result["asapquery"]["summary"],
                         {"NotRun": {"error": "ASAPQuery's planner: refused"}})


class SavedVictoriaMetricsRunTest(unittest.TestCase):
    def saved(self, directory, settings, workload, sha256):
        path = os.path.join(directory, "victoriametrics-run")
        summary = os.path.join(path, "results", "victoriametrics", "w__query-text.scheduled.json")
        os.makedirs(os.path.dirname(summary))
        scheduled.write_json(summary, {"requests": 7})
        scheduled.write_json(os.path.join(directory, "scope-result.json"),
                             {"settings": settings, "workload": workload,
                              "reference": {"system": "VictoriaMetrics", "system_file_sha256": sha256}})
        return path

    def test_a_saved_run_is_reused_only_with_the_same_settings_workload_and_system_file(self):
        args = argparse.Namespace(system_files={"victoriametrics": scheduled.systems.SYSTEM_FILES["victoriametrics"]})
        sha256 = scheduled.systems.file_sha256(args.system_files["victoriametrics"])
        workload = {"name": "w", "start_ms": 0}
        with tempfile.TemporaryDirectory() as directory:
            path = self.saved(directory, {"senders": 4, "arms": ["a"]}, workload, sha256)
            (base, summary), _ = scheduled.saved_victoriametrics_run(args, path, workload,
                                                                     {"senders": 4, "arms": ["b"]})
            self.assertEqual(summary, {"requests": 7})
            for settings, other_workload, refused in (({"senders": 8}, workload, "senders"),
                                                      ({"senders": 4}, {"name": "w", "start_ms": 1}, "workload")):
                with self.assertRaises(SystemExit) as raised:
                    scheduled.saved_victoriametrics_run(args, path, other_workload, settings)
                self.assertIn(refused, str(raised.exception))
        with tempfile.TemporaryDirectory() as directory:
            path = self.saved(directory, {"senders": 4}, workload, "other")
            with self.assertRaises(SystemExit) as raised:
                scheduled.saved_victoriametrics_run(args, path, workload, {"senders": 4})
            self.assertIn("system file", str(raised.exception))
        with tempfile.TemporaryDirectory() as directory:
            self.assertIsNone(scheduled.saved_victoriametrics_run(args, directory, workload, {}))


class PartsTest(unittest.TestCase):
    def test_parts_are_merged_into_one_plan_by_the_installed_backends_merge_script_when_asked(self):
        args = argparse.Namespace(probe_parallel=1, probe_timeout=1, part_size=1, plan_parts="merged",
                                  backend_dir="/install/target/release")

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
        self.assertEqual(merged.call_args.args[0][1:], ["/install/bench/demo/harness/merge_plans.py", merged_plan,
                                                         "arm-part001.json", "arm-part002.json"])
        self.assertEqual(attempts[-1], {"merged_parts": 2, "queries": 2})


class ScheduledArgumentsTest(unittest.TestCase):
    def test_the_reference_is_a_victoriametrics_system_file_and_the_candidate_a_backend_one(self):
        files = scheduled.systems.SYSTEM_FILES
        stderr = io.StringIO()
        with self.assertRaises(SystemExit), contextlib.redirect_stderr(stderr):
            scheduled.main(["--spec", "s.json", "--data-root", "d", "--reference", files["asapquery-backend"],
                            "--candidate", files["victoriametrics"]])
        self.assertIn("--reference is a VictoriaMetrics system file", stderr.getvalue())

    def test_periodic_queries_is_given_the_system_file(self):
        ran = []
        with tempfile.TemporaryDirectory() as directory:
            args = argparse.Namespace(**{**vars(arguments(directory)), **dict(
                system_files={"victoriametrics": "/s/vm.yaml"}, max_core_busy=0.1, written_through_lag_ms=0,
                senders=1, idle_check_interval_ms=1000, speed=None, request_timeout_seconds=None,
                harness_late_limit_ms=None, flush_each_write=None, write_batch_samples=None,
                write_flush_interval_ms=None, write_connections=None, network_interface=[])})
            path = os.path.join(directory, "run")
            summary = os.path.join(path, "results", "victoriametrics", "w__query-text.scheduled.json")

            def run(cmd, env=None, capture=False):
                ran.append(cmd)
                os.makedirs(os.path.dirname(summary))
                scheduled.write_json(summary, {"requests": 1})

            with mock.patch.object(scheduled, "run", run):
                output, result = scheduled.run_engine(args, "victoriametrics", ["--victoriametrics-scope", "r"],
                                                      {"name": "w"}, path, {})
        self.assertEqual(result, {"requests": 1})
        self.assertEqual(ran[0][ran[0].index("--system") + 1], "/s/vm.yaml")
        self.assertEqual(ran[0][ran[0].index("--victoriametrics-scope") + 1], "r")
        self.assertNotIn("--cpu-and-memory", ran[0])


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

    def test_the_speed_is_passed_as_speed(self):
        self.assertNotIn("--speed", self.flags())
        flags = self.flags(speed=4.0)
        self.assertEqual(flags[flags.index("--speed") + 1], "4.0")

    def test_each_network_interface_is_passed(self):
        self.assertNotIn("--network-interface", self.flags())
        self.assertEqual(self.flags(network_interface=["lo", "eth1"])[-4:],
                         ["--network-interface", "lo", "--network-interface", "eth1"])


class PredictabilityTest(unittest.TestCase):
    def test_only_the_declared_classes_are_ad_hoc(self):
        self.assertEqual(scheduled.predictability(["manual"], ["manual"]), "ad_hoc")
        self.assertEqual(scheduled.predictability(["manual", "rule"], ["manual"]),
                         {"predictable": {"known_at": None}})
        self.assertEqual(scheduled.predictability(["adhoc"], []), {"predictable": {"known_at": None}})


if __name__ == "__main__":
    unittest.main()
