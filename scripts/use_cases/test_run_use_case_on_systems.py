#!/usr/bin/env python3

import argparse
import hashlib
import io
import json
import os
import shutil
import stat
import tempfile
import unittest
import urllib.error
import urllib.parse
from unittest import mock

import apply_rules
import run_use_case
import run_use_case_on_systems
from named_parameters import Parameter
from run_use_case_on_systems import (answered_query, backend_arms, backend_commit, backend_rev, cell_of,
                                     cost_comparison, describe_backend_plan, evaluation_counts, evaluation_steps,
                                     harness_measurements, latency, merged_exact, merged_groups, plan_groups,
                                     run_directory, trial_name, truth_errors, workload, workload_name)

SPEC = {
    "metrics": [
        {"name": "cpu", "sample_interval_ms": 500, "non_negative": True,
         "series": [{"count": 3, "labels": {}, "baseline": {}}]},
        {"name": "requests", "sample_interval_ms": 2, "planned_series_count": 100, "label_from_value": "client_id",
         "series": [{"labels": {}, "baseline": {}}]},
    ],
}
QUERY = {"id": "p95", "texts": [{"language": "PromQl", "text": "quantile_over_time(0.95, cpu[5m])"}],
         "evaluation_interval_ms": 60000, "accuracy_metric": "rank"}


class WorkloadTest(unittest.TestCase):
    def test_sources_and_rate_follow_the_in_process_planner_workload(self):
        w = workload(SPEC, [QUERY], 0.05, 0.01)
        self.assertEqual(w["data_workload"]["sources"]["cpu"],
                         {"series_count": 3, "sample_interval": 500, "column_signs": {"value": "non_negative"}})
        self.assertEqual(w["data_workload"]["sources"]["requests"], {"series_count": 100, "sample_interval": 200})
        self.assertAlmostEqual(w["data_workload"]["arrival"]["ingesting"]["rows_per_second"], 6.0 + 500.0)
        query = w["query_workload"]["repeating_queries"][0]
        self.assertEqual(query["requirements"],
                         {"accuracy": {"max_error": 0.05, "failure_probability": 0.01, "accuracy_metric": "rank"}})
        self.assertEqual(query["demand"], {"fixed_interval_at": {"interval": 60000, "evaluation_phase": 0}})

    def test_no_target_is_the_exact_requirement(self):
        self.assertEqual(workload(SPEC, [QUERY], None, 0.01)["query_workload"]["repeating_queries"][0]
                         ["requirements"], {})


class ArmsTest(unittest.TestCase):
    def test_only_arms_that_keep_no_raw_samples(self):
        self.assertEqual(backend_arms(run_use_case.USE_CASES["2"]),
                         ["noraw-eps0.1", "noraw-eps0.05", "noraw-eps0.01", "noraw-eps0.005"])

    def test_a_declared_arm_that_keeps_raw_samples_can_be_named(self):
        class Planned(Exception):
            pass

        def planeval(*args, **kwargs):
            raise Planned

        with tempfile.TemporaryDirectory() as root, mock.patch("sys.stderr"), \
                mock.patch.object(run_use_case_on_systems, "installed_backend", lambda args, key: "/b"), \
                mock.patch.object(run_use_case_on_systems.in_process, "run_binary", planeval):
            with self.assertRaises(Planned):
                run_use_case_on_systems.main(["2", "--arm", "raw-eps0.01", "--runs-root", root])
            with self.assertRaises(SystemExit):
                run_use_case_on_systems.main(["2", "--arm", "raw-eps0.5", "--runs-root", root])


def fake_asapbench(directory, stdout, stderr, status):
    for name, text in (("stdout", stdout), ("stderr", stderr)):
        with open(os.path.join(directory, name), "w") as f:
            f.write(text)
    path = os.path.join(directory, "asapbench")
    with open(path, "w") as f:
        f.write(f"#!/bin/sh\ncat '{directory}/stderr' >&2\ncat '{directory}/stdout'\nexit {status}\n")
    os.chmod(path, os.stat(path).st_mode | stat.S_IEXEC)
    return path


class SystemFilesTest(unittest.TestCase):
    def started(self, spec, **settings):
        calls = []

        def system_bench(args, verb, name, *flags):
            calls.append((verb, name, list(flags)))
            path = os.path.join(root, "deployment.json")
            with open(path, "w") as f:
                json.dump({"reach": {"url": "http://127.0.0.1:18080"}, "state_directory": "/state"}, f)
            return path

        with tempfile.TemporaryDirectory() as root, \
                mock.patch.object(run_use_case_on_systems, "system_bench", system_bench):
            server = run_use_case_on_systems.start_backend(argparse.Namespace(**settings), spec, "plan.json")
        return calls, server

    def test_the_backend_starts_from_its_system_file_with_the_plan_and_the_stream_start(self):
        calls, server = self.started({"start_ms": 1000})
        self.assertEqual(calls, [("start", "asapquery-backend",
                                  ["--plan-file", "plan.json", "--data-start-ms=1000"])])
        self.assertEqual(server.data_directory(), "/state/views")
        calls, _ = self.started({"start_ms": 0}, backend_flag=["--query-threads=2"])
        self.assertEqual(calls[0][2][-2:], ["--server-flag=--query-threads=2", "--data-start-ms=0"])

    def test_no_arm_forwards_queries_to_a_raw_store(self):
        args = argparse.Namespace(candidate="asapquery-backend", failure_probability=0.01)
        self.assertIsNone(run_use_case_on_systems.arm_details(args, "raw-eps0.01")["raw_store"])

    def test_the_record_start_prints_is_read_and_a_failed_start_tells_the_recipes_last_line(self):
        with tempfile.TemporaryDirectory() as root, mock.patch("sys.stderr"):
            args = argparse.Namespace(system_files={"asapquery-backend": "backend.yaml"}, benchmark_setting=[])
            args.asapbench = fake_asapbench(root, "/state/deployment.json\n", "install\n", 0)
            self.assertEqual(run_use_case_on_systems.system_bench(args, "start", "asapquery-backend"),
                             "/state/deployment.json")
            args.asapbench = fake_asapbench(
                root, "", "the server did not start\nunknown sketch in the plan\nError: up of the recipe exited\n"
                          "\nCaused by:\n    the system was stopped\n", 1)
            with self.assertRaises(RuntimeError) as raised:
                run_use_case_on_systems.system_bench(args, "start", "asapquery-backend", "--plan-file", "p.json")
        self.assertEqual(run_use_case_on_systems.data_plane_refusal(raised.exception),
                         "the data plane did not start with the plan: unknown sketch in the plan")

    def test_the_backend_is_planned_with_the_control_plane_install_built(self):
        with mock.patch.object(run_use_case_on_systems, "system_bench",
                               lambda args, verb, name: f"/install/{verb}/{name}"):
            self.assertEqual(run_use_case_on_systems.installed_backend(argparse.Namespace()),
                             "/install/install/asapquery-backend/target/release")

    def test_two_systems_of_one_adapter_differ_only_in_their_system_files(self):
        old = run_use_case_on_systems.SYSTEM_FILES["asapquery-backend"]
        new = os.path.join(os.path.dirname(old), "asapdb.yaml")
        args = argparse.Namespace(reference=old, candidate=new, backend_dir="/b")
        args.system_files = run_use_case_on_systems.system_files(argparse.ArgumentParser(), args)
        self.assertEqual(args.system_files, {"asapquery-backend": old, "asapdb": new})
        self.assertEqual([run_use_case_on_systems.display_name(args, key) for key in args.system_files],
                         ["ASAPQuery-backend", "AsapDB"])
        self.assertEqual([run_use_case_on_systems.plan_command(args, key) for key in args.system_files],
                         [["/b/control_plane"], ["/b/asapdb-cli", "plan"]])
        self.assertEqual([run_use_case_on_systems.system_file_setting(path, "merge_plans_script")
                          for path in args.system_files.values()],
                         ["bench/demo/harness/merge_plans.py", "eval/harness/merge_plans.py"])
        with tempfile.TemporaryDirectory() as root:
            newer = os.path.join(root, "asapdb-newer.yaml")
            shutil.copy(new, newer)
            args = argparse.Namespace(reference=new, candidate=newer)
            args.system_files = run_use_case_on_systems.system_files(argparse.ArgumentParser(), args)
        self.assertEqual([run_use_case_on_systems.display_name(args, key) for key in args.system_files],
                         ["AsapDB (asapdb)", "AsapDB (asapdb-newer)"])

    def test_a_setting_the_system_file_lacks_is_named(self):
        with self.assertRaises(SystemExit) as raised:
            run_use_case_on_systems.system_file_setting(run_use_case_on_systems.SYSTEM_FILES["victoriametrics"],
                                                        "planner_command")
        self.assertIn("settings.planner_command is missing", str(raised.exception))

    def test_reference_and_candidate_are_system_files_of_two_systems_this_script_runs(self):
        parser = argparse.ArgumentParser()
        files = run_use_case_on_systems.SYSTEM_FILES
        args = argparse.Namespace(reference=files["asapquery-backend"], candidate=files["victoriametrics"])
        self.assertEqual(run_use_case_on_systems.system_files(parser, args),
                         {"asapquery-backend": files["asapquery-backend"],
                          "victoriametrics": files["victoriametrics"]})
        self.assertEqual((args.reference, args.candidate), ("asapquery-backend", "victoriametrics"))
        cluster = os.path.join(run_use_case_on_systems.REPO, "systems", "victoriametrics-cluster.yaml")
        args = argparse.Namespace(reference=files["victoriametrics"], candidate=cluster)
        self.assertEqual(run_use_case_on_systems.system_files(parser, args),
                         {"victoriametrics": files["victoriametrics"], "victoriametrics-cluster": cluster})
        self.assertEqual([run_use_case_on_systems.display_name(args, key) for key in (args.reference, args.candidate)],
                         ["VictoriaMetrics", "VictoriaMetrics (victoriametrics-cluster)"])
        for reference, candidate, error in ((files["victoriametrics"], files["victoriametrics"], "the same system"),
                                            (os.path.join(run_use_case_on_systems.REPO, "systems", "clickhouse.yaml"),
                                             files["asapquery-backend"], "a system file of clickhouse"),
                                            ("missing.yaml", files["asapquery-backend"], "no system file")):
            with self.assertRaises(SystemExit), mock.patch("sys.stderr") as stderr:
                run_use_case_on_systems.system_files(parser, argparse.Namespace(reference=reference,
                                                                                candidate=candidate))
            self.assertIn(error, "".join(c.args[0] for c in stderr.write.call_args_list))

    def test_a_systems_data_is_moved_into_the_run_when_kept_and_deleted_otherwise(self):
        with tempfile.TemporaryDirectory() as root:
            data, kept_as = os.path.join(root, "state", "storage"), os.path.join(root, "run", "vm-data")
            os.makedirs(data)
            os.makedirs(os.path.dirname(kept_as))
            run_use_case_on_systems.kept_or_deleted(argparse.Namespace(keep_data=True), data, kept_as)
            self.assertEqual((os.path.isdir(data), os.path.isdir(kept_as)), (False, True))
            os.makedirs(data)
            run_use_case_on_systems.kept_or_deleted(argparse.Namespace(keep_data=False), data, kept_as)
            self.assertEqual((os.path.isdir(data), os.path.isdir(kept_as)), (False, True))
            run_use_case_on_systems.kept_or_deleted(argparse.Namespace(keep_data=True), data, kept_as)

    def test_periodic_queries_is_given_the_system_file(self):
        ran = []
        args = argparse.Namespace(asapbench="asapbench", system_files={"victoriametrics": "/s/vm.yaml"},
                                  max_core_busy=0.1, data_root="d", speed=None,
                                  benchmark_setting=["connect_timeout_seconds=9"])
        with mock.patch.object(run_use_case_on_systems.subprocess, "run", lambda cmd, **k: ran.append(cmd)), \
                mock.patch("sys.stderr"):
            run_use_case_on_systems.benchmark_external(args, "victoriametrics", "run")
        self.assertEqual(ran[0][ran[0].index("--system") + 1], "/s/vm.yaml")
        self.assertEqual(ran[0][-2:], ["--benchmark-setting", "connect_timeout_seconds=9"])
        self.assertNotIn("--cpu-and-memory", ran[0])


def arm_result(cpu_source, cpu_ns, memory, marks=(), ingest_ns=(0,), evaluate_ns=(0,)):
    def jobs(steps):
        return [{"marks": list(marks), "median": {"process_cpu_ns": ns}} for ns in steps]
    return {"cpu_source": cpu_source, "server_cpu_ns_whole_arm": cpu_ns, "server_memory_after": memory,
            "ingest": jobs(ingest_ns), "evaluate": jobs(evaluate_ns)}


class HarnessMeasurementsTest(unittest.TestCase):
    def test_a_cgroup_server_adds_up_its_cells(self):
        memory = {"current_bytes": 100, "anon_bytes": 0, "file_bytes": 0, "lifetime_peak_bytes": 300}
        out = harness_measurements([arm_result("cgroup /g/cpu.stat", 2_000_000_000, memory,
                                               ingest_ns=(1_000_000_000, 500_000_000), evaluate_ns=(250_000_000,)),
                                    None,
                                    arm_result("cgroup /g/cpu.stat", 500_000_000,
                                               {**memory, "current_bytes": 150, "lifetime_peak_bytes": 400},
                                               ingest_ns=(250_000_000,), evaluate_ns=(125_000_000,))])
        self.assertEqual(out, {"cpu and memory": "cgroup /g/cpu.stat", "cpu seconds": 2.5,
                               "ingest cpu seconds": 1.75, "query cpu seconds": 0.375,
                               "peak resident bytes": 400, "resident bytes at end": 150,
                               "harness thread pinned": True})

    def test_a_server_without_a_group_is_not_measured(self):
        out = harness_measurements([arm_result("not measured", None, None, ["NotPinned", "IdleNotChecked"])])
        self.assertEqual(out, {"cpu and memory": "not measured", "cpu seconds": None, "ingest cpu seconds": None,
                               "query cpu seconds": None, "peak resident bytes": None,
                               "resident bytes at end": None, "harness thread pinned": False})

    def test_a_kernel_without_memory_peak_has_no_peak(self):
        memory = {"current_bytes": 100, "anon_bytes": 0, "file_bytes": 0, "lifetime_peak_bytes": None}
        out = harness_measurements([arm_result("cgroup /g/cpu.stat", 1_000_000_000, memory),
                                    arm_result("cgroup /g/cpu.stat", 1_000_000_000, memory)])
        self.assertEqual((out["cpu seconds"], out["peak resident bytes"], out["resident bytes at end"]),
                         (2.0, None, 100))


def answers(*values):
    return [{"time": 1000 * i, "series": {}, "value": v, "exact_plan": {"relative_error": e}}
            for i, (v, e) in enumerate(values)]


class ExactTest(unittest.TestCase):
    def test_truth_stands_in_for_a_query_victoriametrics_does_not_support(self):
        victoriametrics = {"use_case": "u", "queries": [
            {"id": "a", "answers": answers((1.0, 0.0)), "costs": [{"time": 0, "query_seconds": 0.1}]},
            {"id": "b", "unsupported": "unsupported function", "costs": []}]}
        truth = {"queries": [{"id": "a", "answers": answers((1.0, 0.0))},
                             {"id": "b", "answers": answers((2.0, 0.0)), "costs": [{"refresh_seconds": 1}]}]}
        exact, sources = merged_exact(victoriametrics, truth)
        self.assertEqual([q["id"] for q in exact["queries"]], ["a", "b"])
        self.assertEqual(exact["queries"][1]["answers"][0]["value"], 2.0)
        self.assertEqual(exact["queries"][1]["costs"], [])
        self.assertEqual(sources["a"], "VictoriaMetrics")
        self.assertIn("does not support", sources["b"])

    def test_victoriametrics_scored_against_truth(self):
        out = truth_errors({"queries": [{"id": "a", "answers": answers((1.0, 0.0), (1.1, 0.1))},
                                        {"id": "b", "unsupported": "x"}]})
        self.assertEqual(out, {"a": {"max relative error": 0.1, "answers differing": 1, "answers": 2}})

    def test_an_answer_against_an_exact_zero_counts_as_differing(self):
        out = truth_errors({"queries": [{"id": "a", "answers": answers((0.5, None), (1.1, 0.1))}]})
        self.assertEqual(out, {"a": {"max relative error": "inf", "answers differing": 2, "answers": 2}})

    def test_the_reference_check_against_truth_is_named_after_the_role(self):
        reference = {"queries": [{"id": "a", "answers": answers((1.1, 0.1))}]}
        checked = {"a": {"max relative error": 0.1, "answers differing": 1, "answers": 1}}
        self.assertEqual(run_use_case_on_systems.truth_check_fields(reference, "VictoriaMetrics"),
                         {"reference_vs_truth": checked, "victoriametrics_vs_truth": checked})
        self.assertEqual(run_use_case_on_systems.truth_check_fields(reference, "ASAPQuery-backend"),
                         {"reference_vs_truth": checked})


class LatencyTest(unittest.TestCase):
    def test_query_latency_is_per_query_evaluation_and_the_step_has_its_own_keys(self):
        document = {"queries": [{"id": "a", "costs": [{"time": 1, "query_seconds": 0.001},
                                                      {"time": 2, "query_seconds": 0.001},
                                                      {"time": 3, "query_seconds": 0.001}]},
                                {"id": "b", "costs": [{"time": 2, "query_seconds": 0.002},
                                                      {"time": 3, "query_seconds": 0.005}]},
                                {"id": "c", "unsupported": "x", "costs": [{"time": 1, "query_seconds": 9.0}]}],
                    "evaluation steps": [{"time": 1, "step seconds": 0.001, "queries": ["a"]},
                                         {"time": 2, "step seconds": 0.003, "queries": ["a", "b"]},
                                         {"time": 3, "step seconds": 0.006, "queries": ["a", "b"]}]}
        out = latency(document)
        self.assertAlmostEqual(out["mean query ms"], 2.0)
        self.assertAlmostEqual(out["median query ms"], 1.0)
        self.assertAlmostEqual(out["p99 query ms"], 5.0)
        self.assertEqual(out["evaluations"], 5)
        self.assertAlmostEqual(out["mean evaluation step ms"], 10 / 3)
        self.assertAlmostEqual(out["median evaluation step ms"], 3.0)
        self.assertEqual(out["evaluation steps"], 3)
        self.assertAlmostEqual(out["queries per evaluation step"], 5 / 3)

    def test_no_evaluation_no_latency(self):
        self.assertEqual(latency({"queries": [{"id": "a", "unsupported": "x"}], "evaluation steps": []}), {})


def plan_node(node, payload, parameters=None, lifetime="None"):
    return {"id": node, "payload": payload, "parameters": parameters, "lifetime": lifetime}


class PlanTest(unittest.TestCase):
    def test_sketches_and_materialized_views_below_the_query_root(self):
        kept = {"AcrossEvaluations": "Memory"}
        plan = {"wire_version": 15, "query_texts": ["a", "b"], "dag": {
            "nodes": [plan_node(0, {"NonASAP": {"Scan": {}}}, lifetime=kept),
                      plan_node(1, {"ASAP": {"SummaryTumblingWindowChain": {}}}, {"Kll": {"k": 200}}, kept),
                      plan_node(2, {"ASAP": {"SummaryMerge": {}}}, {"Kll": {"k": 200}}, {"OneEvaluation": "Memory"}),
                      plan_node(3, {"ASAP": {"SummaryTumblingWindowChain": {}}}, {"Kmv": {"k": 4323}}, kept),
                      plan_node(4, {"ASAP": {"FinalizeExactAccumulator": {}}})],
            "edges": [{"producer": 0, "consumer": 1}, {"producer": 1, "consumer": 2}, {"producer": 0, "consumer": 3},
                      {"producer": 0, "consumer": 4}],
            "roots": [2, 3], "scalar_roots": []}}
        self.assertEqual(describe_backend_plan(plan, "a"), 'Kll {"k":200} (1 materialized views)')
        self.assertEqual(describe_backend_plan(plan, "b"), 'Kmv {"k":4323} (1 materialized views)')
        plan["query_texts"].append("c")
        plan["dag"]["roots"].append(4)
        self.assertEqual(describe_backend_plan(plan, "c"), "exact (0 materialized views)")


def planner(unplannable, conflicts, too_slow=None, asked=None):
    def control_plane(binary, spec, queries, arm, workdir, name, timeout=None, **_):
        ids = {q["id"] for q in queries}
        if asked is not None:
            asked.append((sorted(ids), timeout))
        if ids & unplannable:
            return None, "unsupported"
        if any(pair <= ids for pair in conflicts):
            return None, "not together"
        if too_slow is not None and len(ids) >= too_slow:
            return None, f"planning did not finish in {timeout:g} s"
        return f"{name}-plan.json", {"ids": sorted(ids)}
    return control_plane


def spec_of(*ids):
    return {"queries": [{"id": i} for i in ids]}


class PlanGroupsTest(unittest.TestCase):
    def groups(self, spec, unplannable=(), conflicts=(), too_slow=None, asked=None):
        with mock.patch.object(run_use_case_on_systems, "control_plane",
                               planner(set(unplannable), [set(c) for c in conflicts], too_slow, asked)):
            groups, unsupported = plan_groups(["cp"], spec, "noraw", "/tmp", timeout=60)
        return [[q["id"] for q in members] for _, _, members in groups], unsupported

    def test_one_group_when_everything_plans_together(self):
        self.assertEqual(self.groups(spec_of("a", "b", "c")), ([["a", "b", "c"]], {}))

    def test_unplannable_queries_are_recorded_and_the_rest_plan_together(self):
        asked = []
        groups, unsupported = self.groups(spec_of("a", "b", "c"), unplannable={"b"}, asked=asked)
        self.assertEqual(groups, [["a", "c"]])
        self.assertEqual(unsupported, {"b": "unsupported"})
        self.assertEqual(asked, [(["a", "b", "c"], 60), (["a"], None), (["b"], None), (["c"], None),
                                 (["a", "c"], 60)])

    def test_the_supported_queries_plan_alone_when_they_do_not_plan_together(self):
        groups, unsupported = self.groups(spec_of("a", "b", "c"), unplannable={"b"}, conflicts=[("a", "c")])
        self.assertEqual(groups, [["a"], ["c"]])
        self.assertEqual(unsupported, {"b": "unsupported"})

    def test_the_supported_queries_plan_alone_when_planning_them_together_takes_too_long(self):
        groups, unsupported = self.groups(spec_of("a", "b", "c", "d"), unplannable={"b"}, too_slow=2)
        self.assertEqual(groups, [["a"], ["c"], ["d"]])
        self.assertEqual(unsupported, {"b": "unsupported"})

    def test_the_same_queries_are_not_planned_together_twice(self):
        asked = []
        self.groups(spec_of("a", "b"), too_slow=2, asked=asked)
        self.assertEqual(asked, [(["a", "b"], 60), (["a"], None), (["b"], None)])

    def test_queries_that_do_not_plan_together_plan_alone(self):
        groups, unsupported = self.groups(spec_of("a", "b", "c"), conflicts=[("a", "c")])
        self.assertEqual(groups, [["a"], ["b"], ["c"]])
        self.assertEqual(unsupported, {})

    def test_no_group_when_nothing_plans(self):
        self.assertEqual(self.groups(spec_of("a"), unplannable={"a"}), ([], {"a": "unsupported"}))


class MergedGroupsTest(unittest.TestCase):
    def test_answers_follow_spec_order_and_costs_add_up(self):
        def ran(ids, cpu, peak):
            asked = {"use_case": "u", "run_seconds": 1.0, "write": {"samples": 1},
                     "queries": [{"id": i, "costs": [{"query_seconds": 0.002}], "failed_evaluations": 0}
                                 for i in ids],
                     "evaluation steps": [{"time": 60000, "step seconds": 0.002, "queries": ids}]}
            return asked, {"cpu seconds": cpu, "ingest cpu seconds": cpu * 0.75, "query cpu seconds": cpu * 0.25,
                           "peak resident bytes": peak, "failed evaluations": {}, "data writes": 1}
        asked, summary = merged_groups(spec_of("a", "b", "c"), [ran(["c"], 1.0, 10), ran(["a", "b"], 2.0, 30)])
        self.assertEqual([q["id"] for q in asked["queries"]], ["a", "b", "c"])
        self.assertEqual([g["queries"] for g in asked["groups"]], [["c"], ["a", "b"]])
        self.assertEqual(summary["instances"], 2)
        self.assertEqual(summary["data writes"], 2)
        self.assertEqual(summary["cpu seconds"], 3.0)
        self.assertEqual(summary["peak resident bytes"], 40)
        self.assertEqual(summary["largest instance peak resident bytes"], 30)
        self.assertEqual(summary["ingest cpu seconds"], 2.25)
        self.assertEqual(summary["largest instance ingest cpu seconds"], 1.5)
        self.assertEqual(summary["query cpu seconds"], 0.75)
        self.assertIn("ingested 2 times", summary["ingest cpu seconds are"])
        self.assertEqual(summary["evaluations"], 3)
        self.assertEqual(summary["evaluation steps"], 2)

    def test_one_group_is_returned_unchanged(self):
        only = ({"queries": []}, {"cpu seconds": 1.0})
        self.assertIs(merged_groups(spec_of(), [only]), only)


class CostComparisonTest(unittest.TestCase):
    def test_latency_over_shared_queries_and_cpu_flagged_when_the_queries_differ(self):
        def document(costs):
            return {"queries": [{"id": i, "costs": [{"query_seconds": s} for s in seconds]} if seconds is not None
                                else {"id": i, "unsupported": "no"} for i, seconds in costs.items()]}
        reference = document({"a": [0.001, 0.003], "b": None})
        candidate = document({"a": [0.002], "b": [0.5]})
        summaries = ({}, {})
        out = cost_comparison(("R", "C"), (reference, candidate), summaries)
        self.assertEqual(out["queries both systems asked"], ["a"])
        self.assertFalse(out["cpu and memory comparable"])
        self.assertIn("R asked a and C asked a, b", out["cpu and memory"])
        self.assertEqual(summaries[0]["queries asked"], ["a"])
        self.assertEqual(summaries[1]["queries asked"], ["a", "b"])
        self.assertAlmostEqual(summaries[1]["latency over the queries both systems asked"]["median query ms"], 2.0)
        self.assertAlmostEqual(summaries[0]["latency over the queries both systems asked"]["mean query ms"], 2.0)
        same = cost_comparison(("R", "C"), (candidate, candidate), ({}, {}))
        self.assertTrue(same["cpu and memory comparable"])


class EvaluationCountsTest(unittest.TestCase):
    def test_empty_and_failed_evaluations(self):
        query = {"evaluations": 3, "failed_evaluations": 1,
                 "costs": [{"series_returned": 0}, {"series_returned": 2}, {"series_returned": None}]}
        self.assertEqual(evaluation_counts(query),
                         {"evaluations": 3, "failed evaluations": 1, "empty evaluations": 1,
                          "median query ms": None})

    def test_median_query_time_of_the_evaluations_that_were_timed(self):
        query = {"costs": [{"query_seconds": 0.001}, {"query_seconds": 0.003}, {"query_seconds": 0.002},
                           {"series_returned": 1}]}
        self.assertAlmostEqual(evaluation_counts(query)["median query ms"], 2.0)


class BenchmarkExternalTest(unittest.TestCase):
    def test_one_workload_holds_every_query_of_the_server_each_asked_from_its_own_window(self):
        spec = {"name": "uc", "start_ms": 0, "duration_ms": 60000, "seed": 1, "metrics": [],
                "queries": [QUERY, {**QUERY, "id": "p99 canary"}]}
        with tempfile.TemporaryDirectory() as root:
            path = os.path.join(root, "run")
            name = run_directory(path, spec, spec["queries"], "noraw-eps0.05", "noraw-eps0.05 group")
            self.assertEqual(name, "noraw-eps0.05-group")
            self.assertEqual(os.listdir(os.path.join(path, "workloads")), ["noraw-eps0.05-group.json"])
            with open(os.path.join(path, "workloads", "noraw-eps0.05-group.json")) as f:
                written = json.load(f)
            self.assertEqual((written["name"], [q["id"] for q in written["queries"]]),
                             ("noraw-eps0.05-group", ["p95", "p99 canary"]))
            self.assertIs(written["each_query_from_own_window"], True)
            self.assertEqual(written["seed"], 1)
            with open(os.path.join(path, "plans", "noraw-eps0.05", "variant.json")) as f:
                self.assertEqual(json.load(f), {"substitutions_allowed": True, "plans": False})
            self.assertEqual(sorted(os.listdir(path)), ["data", "plans", "results", "workloads"])

    def test_a_cell_gives_its_result_or_why_it_did_not_run(self):
        with tempfile.TemporaryDirectory() as path:
            results = os.path.join(path, "results", "victoriametrics")
            os.makedirs(results)
            for name, outcome in (("a", "Ran"), ("b", {"NotRun": {"error": "the job failed: query b: 422"}}),
                                  ("c", {"NoPlan": {"reason": "ExcludedByDeployment"}})):
                with open(os.path.join(results, f"{name}__v.cell.json"), "w") as f:
                    json.dump({"engine": "victoriametrics", "workload": name, "variant": "v", "outcome": outcome}, f)
            with open(os.path.join(results, "a__v.json"), "w") as f:
                json.dump({"answers": []}, f)
            self.assertEqual(cell_of(path, "victoriametrics", "a", "v"), ({"answers": []}, None))
            self.assertEqual(cell_of(path, "victoriametrics", "b", "v"),
                             (None, {"failed": "the job failed: query b: 422"}))
            self.assertEqual(cell_of(path, "victoriametrics", "c", "v"), (None, {"unsupported": "ExcludedByDeployment"}))

    def test_a_query_that_failed_at_run_time_is_a_failure_of_that_query_and_the_other_keeps_its_answers(self):
        spec = {"name": "uc", "start_ms": 0, "duration_ms": 120000, "metrics": [],
                "queries": [QUERY, {**QUERY, "id": "p99"}]}
        reason = "the job failed: query p99: 422 Unprocessable Entity: the query matches more than 300000 series"
        started = []

        def start(args, name, plan_file=None, flags=()):
            started.append(name)
            return FakeServer()

        def cell_of_(path, engine, workload_, variant):
            with open(os.path.join(path, "workloads", f"{workload_}.json")) as f:
                ids = [q["id"] for q in json.load(f)["queries"]]
            return (None, {"failed": reason}) if "p99" in ids else (ran_result(ids), None)

        with tempfile.TemporaryDirectory() as root, mock.patch("sys.stderr"), \
                mock.patch.object(run_use_case_on_systems, "start_system", start), \
                mock.patch.object(run_use_case_on_systems, "refused_queries", lambda url, queries, at_ms, *rest: {}), \
                mock.patch.object(run_use_case_on_systems, "benchmark_external", lambda *a, **k: None), \
                mock.patch.object(run_use_case_on_systems, "cell_of", cell_of_):
            document, summary = run_use_case_on_systems.run_unplanned(
                argparse.Namespace(speed=None, keep_data=True, query_check_timeout_seconds=60), "victoriametrics", "spec.json", spec, root, None)
            self.assertEqual(sorted(os.listdir(os.path.join(root, "victoriametrics-each-query-run", "workloads"))),
                             ["p95.json", "p99.json"])
        self.assertEqual(started, ["victoriametrics", "victoriametrics"])
        p95, p99 = document["queries"]
        self.assertEqual((p95["evaluations"], "failed" in p95, p95["failed_evaluations"]), (1, False, 0))
        self.assertEqual((p99["failed"], p99["failures"], p99["failed_evaluations"], "unsupported" in p99),
                         (reason, [reason], 1, False))
        self.assertEqual(run_use_case_on_systems.failed_queries(document), {"p99": reason})
        self.assertEqual((summary["failed"], summary["failed evaluations"], summary["data writes"]),
                         ({"p99": reason}, {"p99": 1}, 1))
        self.assertEqual(summary["ran again one query per workload"], [{"queries": ["p95", "p99"], "failed": reason}])
        truth = {"queries": [{"id": "p95", "answers": answers((1.0, 0.0))}, {"id": "p99", "answers": []}]}
        exact, sources = merged_exact(document, truth)
        self.assertEqual(exact["queries"], document["queries"])
        self.assertEqual(sources["p95"], "VictoriaMetrics")
        self.assertIn("failed while running", sources["p99"])
        report = run_use_case_on_systems.query_report(
            spec, document, {"queries": [{"id": "p95", "costs": []}, dict(p99)]}, {}, {},
            ("VictoriaMetrics", "ASAPQuery-backend"))
        self.assertNotIn("failed", report["p95"]["VictoriaMetrics"])
        self.assertEqual(report["p99"]["VictoriaMetrics"]["failed"], reason)
        self.assertEqual(report["p99"]["ASAPQuery-backend"]["failed"], reason)

    def test_a_query_of_a_data_plane_that_failed_is_run_alone_and_the_others_keep_their_answers(self):
        spec = {"name": "uc", "start_ms": 0, "duration_ms": 120000, "metrics": [],
                "queries": [text_query("q1"), text_query("q2"), text_query("q3")]}
        reason = "the job failed: query q2: request timed out"
        started = []

        def cell_of_(path, engine, workload_, variant):
            with open(os.path.join(path, "workloads", f"{workload_}.json")) as f:
                ids = [q["id"] for q in json.load(f)["queries"]]
            return (None, {"failed": reason}) if "q2" in ids else (ran_result(ids), None)

        with tempfile.TemporaryDirectory() as root, mock.patch("sys.stderr"), \
                mock.patch.object(run_use_case_on_systems, "plan_groups",
                                  lambda binary, spec_, arm, workdir, **asked: (
                                      [("plan.json", {}, list(spec_["queries"]))], {})), \
                mock.patch.object(run_use_case_on_systems, "start_backend",
                                  lambda args, spec_, plan, key: FakeServer(data=os.path.join(root, "v"))), \
                mock.patch.object(run_use_case_on_systems, "benchmark_external", ran_in(started)), \
                mock.patch.object(run_use_case_on_systems, "cell_of", cell_of_):
            asked, summary, _, unsupported = run_use_case_on_systems.run_planned(
                argparse.Namespace(backend_dir=root, speed=None, keep_data=True, joint_plan_timeout=1800,
                                      failure_probability=0.01, system_files=run_use_case_on_systems.SYSTEM_FILES),
                "asapquery-backend", "spec.json",
                spec, "noraw", root, None)
        self.assertEqual(started, ["noraw", "noraw-query-q1", "noraw-query-q2", "noraw-query-q3"])
        self.assertEqual([(q["id"], q["evaluations"], q.get("failed"), q["failed_evaluations"])
                          for q in asked["queries"]],
                         [("q1", 1, None, 0), ("q2", 0, reason, 1), ("q3", 1, None, 0)])
        self.assertEqual((unsupported, summary["failed"], summary["failed evaluations"], summary["data writes"]),
                         ({}, {"q2": reason}, {"q2": 1}, 2))
        self.assertEqual(summary["ran again one query per workload"],
                         [{"queries": ["q1", "q2", "q3"], "failed": reason}])

    def test_a_query_alone_that_failed_before_it_was_asked_has_no_failed_evaluation(self):
        busy = "the job failed: core 3 is 40% busy (load average 1.2), above the 10% limit"
        document = run_use_case_on_systems.asked_cells({"name": "uc", "queries": [QUERY]}, "VictoriaMetrics",
                                                       [([QUERY], (None, {"failed": busy}))], None)
        self.assertEqual((document["queries"][0]["failed"], document["queries"][0]["failed_evaluations"]), (busy, 0))

    def test_an_arm_result_becomes_answers_and_per_evaluation_costs(self):
        result = {"answers": [[60000, {"p95": [[{"host": "a"}, 2.0], [{"host": "b"}, None]]}],
                              [120000, {"p95": []}]],
                  "evaluate": [{"median": {"wall_ns": 2_500_000, "report": {"query_wall_ns": {"p95": 2_000_000}}}},
                               {"median": {"wall_ns": 1_500_000, "report": {"query_wall_ns": {"p95": 1_000_000}}}}]}
        self.assertEqual(answered_query({**QUERY, "threshold": 3000}, result)["threshold"], 3000.0)
        self.assertIsInstance(answered_query({**QUERY, "threshold": 3000}, result)["threshold"], float)
        query = answered_query({**QUERY, "unit": "s", "threshold": 1.5}, result)
        self.assertEqual(query["answers"], [{"time": 60000, "series": {"host": "a"}, "value": 2.0}])
        self.assertEqual(query["not_finite_answers"], 1)
        self.assertEqual(query["costs"], [{"time": 60000, "query_seconds": 0.002, "series_returned": 2},
                                          {"time": 120000, "query_seconds": 0.001, "series_returned": 0}])
        self.assertEqual((query["promql"], query["unit"], query["threshold"], query["evaluations"]),
                         ("quantile_over_time(0.95, cpu[5m])", "s", 1.5, 2))

    def test_a_query_is_answered_and_timed_only_where_it_was_asked_each_by_its_own_request(self):
        result = {"answers": [[60000, {"short": [[{}, 1.0]]}],
                              [120000, {"short": [[{}, 2.0]], "p95": [[{}, 3.0]]}]],
                  "evaluate": [{"median": {"wall_ns": 1_000_000, "report": {"query_wall_ns": {"short": 900_000}}}},
                               {"median": {"wall_ns": 3_000_000,
                                           "report": {"query_wall_ns": {"short": 1_000_000, "p95": 1_800_000}}}}]}
        query = answered_query(QUERY, result)
        self.assertEqual(query["answers"], [{"time": 120000, "series": {}, "value": 3.0}])
        self.assertEqual(query["costs"], [{"time": 120000, "series_returned": 1, "query_seconds": 0.0018}])
        self.assertEqual(query["evaluations"], 1)
        short = answered_query({**QUERY, "id": "short"}, result)
        self.assertEqual(short["costs"], [{"time": 60000, "series_returned": 1, "query_seconds": 0.0009},
                                          {"time": 120000, "series_returned": 1, "query_seconds": 0.001}])
        self.assertEqual(evaluation_steps(result),
                         [{"time": 60000, "step seconds": 0.001, "queries": ["short"]},
                          {"time": 120000, "step seconds": 0.003, "queries": ["p95", "short"]}])
        untimed = {**result, "evaluate": [{"median": {"wall_ns": 1_000_000}}, {"median": {"wall_ns": 3_000_000}}]}
        self.assertEqual(answered_query({**QUERY, "id": "short"}, untimed)["costs"],
                         [{"time": 60000, "series_returned": 1}, {"time": 120000, "series_returned": 1}])
        self.assertEqual(workload_name("a/b__c"), "a-b_c")
        self.assertEqual(workload_name("top10_clients"), "top10_clients")


class BackendBuildTest(unittest.TestCase):
    def build(self, root, commit, names=("control_plane", "data_plane")):
        binaries = os.path.join(root, "target", "release")
        os.makedirs(binaries)
        record = f"commit {commit}\nrustc rustc 1.100.0\n"
        for binary in names:
            with open(os.path.join(binaries, binary), "wb") as f:
                f.write(f"{binary} of {commit}".encode())
            record += f"{binary}_sha256 {hashlib.sha256(f'{binary} of {commit}'.encode()).hexdigest()}\n"
        with open(os.path.join(root, "build.txt"), "w") as f:
            f.write(record)
        return binaries

    def test_the_backend_revision_is_the_commit_its_build_records(self):
        commit = "8263b22b6880f03f7c14fc08a182c27b7f617f34"
        with tempfile.TemporaryDirectory() as root:
            binaries = self.build(os.path.join(root, "pinned"), commit)
            self.assertEqual(backend_commit(binaries), commit)
            self.assertEqual(backend_rev(binaries), (commit[:8], None))
            asapdb = self.build(os.path.join(root, "asapdb"), commit, ("asapdb-cli", "asapdb-server"))
            self.assertEqual(backend_commit(asapdb), commit)

    def test_binaries_other_than_the_ones_build_txt_records_have_no_known_commit(self):
        commit = "8263b22b6880f03f7c14fc08a182c27b7f617f34"
        with tempfile.TemporaryDirectory() as root:
            binaries = self.build(os.path.join(root, "pinned"), commit)
            with open(os.path.join(binaries, "data_plane"), "ab") as f:
                f.write(b" rebuilt from changed sources")
            self.assertIsNone(backend_commit(binaries))
            os.remove(os.path.join(binaries, "control_plane"))
            self.assertEqual(run_use_case_on_systems.recorded_build(binaries), (commit, ["control_plane",
                                                                                         "data_plane"]))


class FakeServer:
    def __init__(self, reach=None, data=None):
        self.record = {"reach": reach or {"url": "http://vm"}}
        self.data = data

    def data_directory(self):
        return self.data

    def stop(self):
        pass


def ran_in(started):
    return lambda args, engine, path: started.append(os.path.basename(path)[:-len("-run")])


def ran_result(ids):
    job = {"median": {"wall_ns": 1_000_000, "report": {"query_wall_ns": {i: 1_000_000 for i in ids}}}, "marks": []}
    return {"answers": [[1000, {i: [[{}, 1.0]] for i in ids}]], "evaluate": [job], "ingest": [job],
            "ingested_samples": 10, "cpu_source": "not measured"}


def text_query(i):
    return {"id": i, "texts": [{"language": "PromQl", "text": f"sum({i})"}], "window_ms": 1000,
            "evaluation_interval_ms": 1000}


class VictoriaMetricsRefusalTest(unittest.TestCase):
    def test_a_query_victoriametrics_refuses_before_the_data_is_unsupported(self):
        def get_(url, timeout=5):
            if "entropy_over_time" in urllib.parse.unquote_plus(url):
                raise urllib.error.HTTPError(url, 422, "Unprocessable Entity", {}, io.BytesIO(
                    b'{"status":"error","errorType":"422","error":"unsupported function \\"entropy_over_time\\""}'))
            if "broken" in url:
                raise urllib.error.HTTPError(url, 503, "Service Unavailable", {}, io.BytesIO(b""))
            return 200, '{"status":"success","data":{"resultType":"vector","result":[]}}'

        entropy = {"id": "entropy", "texts": [{"language": "PromQl", "text": "entropy_over_time(b[1m])"}]}
        with mock.patch.object(run_use_case_on_systems, "get", get_):
            self.assertEqual(run_use_case_on_systems.refused_queries("http://vm", [text_query("q1"), entropy], 0, "MetricsQl",
                                                                     60),
                             {"entropy": 'unsupported function "entropy_over_time"'})
            with self.assertRaises(urllib.error.HTTPError):
                run_use_case_on_systems.refused_queries("http://vm", [text_query("broken")], 0, "MetricsQl", 60)

    def test_the_server_runs_only_the_queries_it_accepts_and_lists_the_others_as_unsupported(self):
        spec = {"name": "x", "start_ms": 0, "duration_ms": 1000, "metrics": [],
                "queries": [text_query("q1"), text_query("q2"), text_query("q3")]}
        asked = []

        def cell_of_(path, engine, workload_, variant):
            with open(os.path.join(path, "workloads", f"{workload_}.json")) as f:
                asked.extend(q["id"] for q in json.load(f)["queries"])
            return ran_result(asked), None

        with tempfile.TemporaryDirectory() as root, \
                mock.patch.object(run_use_case_on_systems, "start_system",
                                  lambda args, name, plan_file=None, flags=(): FakeServer(data=os.path.join(root, "d"))), \
                mock.patch.object(run_use_case_on_systems, "refused_queries",
                                  lambda url, queries, at_ms, *rest: {"q2": "unsupported function"}), \
                mock.patch.object(run_use_case_on_systems, "benchmark_external", lambda *a, **k: None), \
                mock.patch.object(run_use_case_on_systems, "cell_of", cell_of_):
            args = argparse.Namespace(speed=None, keep_data=True, query_check_timeout_seconds=60)
            document, summary = run_use_case_on_systems.run_unplanned(args, "victoriametrics", "spec.json", spec,
                                                                      root, None)
        self.assertEqual(asked, ["q1", "q3"])
        self.assertEqual([(q["id"], q.get("unsupported"), q["evaluations"]) for q in document["queries"]],
                         [("q1", None, 1), ("q2", "unsupported function", 0), ("q3", None, 1)])
        self.assertEqual((summary["unsupported"], summary["failed"], summary["data writes"]),
                         ({"q2": "unsupported function"}, {}, 1))

    def test_a_server_that_refuses_every_query_records_no_earlier_engine_run(self):
        spec = {"name": "x", "start_ms": 0, "duration_ms": 1000, "metrics": [], "queries": [text_query("q1")]}
        with tempfile.TemporaryDirectory() as root:
            earlier = os.path.join(root, "victoriametrics-run", "results", "victoriametrics")
            os.makedirs(earlier)
            with open(os.path.join(earlier, "engine-run-20261129T000000.000Z.json"), "w") as f:
                json.dump({"harness_version": "earlier", "machine": {"cpu_model": "earlier"}}, f)
            with mock.patch.object(run_use_case_on_systems, "start_system",
                                   lambda args, name, plan_file=None, flags=(): FakeServer()), \
                    mock.patch.object(run_use_case_on_systems, "refused_queries",
                                      lambda url, queries, at_ms, *rest: {"q1": "unsupported function"}):
                document, _ = run_use_case_on_systems.run_unplanned(argparse.Namespace(speed=None, keep_data=True, query_check_timeout_seconds=60),
                                                                    "victoriametrics", "spec.json", spec, root, None)
        self.assertEqual((document["harness_version"], document["machine"]), (None, None))
        self.assertEqual(document["queries"][0]["unsupported"], "unsupported function")


def every(i, interval_ms):
    return {**text_query(i), "evaluation_interval_ms": interval_ms}


def harness_cell(path, engine, workload_, variant):
    with open(os.path.join(path, "workloads", f"{workload_}.json")) as f:
        queries = json.load(f)["queries"]
    intervals = sorted({q["evaluation_interval_ms"] for q in queries})
    if len(intervals) > 1:
        return None, {"failed": f"workload {workload_}: query runs every {intervals[1]} ms but the first query "
                                f"every {intervals[0]} ms; one interval per workload"}
    return ran_result([q["id"] for q in queries]), None


class EvaluationIntervalsTest(unittest.TestCase):
    def spec(self):
        return {"name": "x", "start_ms": 0, "duration_ms": 120000, "metrics": [],
                "queries": [every("q10", 10000), every("q60", 60000), every("r10", 10000)]}

    def test_one_interval_is_one_workload_and_two_are_one_workload_each(self):
        self.assertEqual(run_use_case_on_systems.interval_groups("vm", [every("a", 10000), every("b", 10000)]),
                         [("vm", [every("a", 10000), every("b", 10000)])])
        self.assertEqual([(name, [q["id"] for q in members])
                          for name, members in run_use_case_on_systems.interval_groups("vm", self.spec()["queries"])],
                         [("vm-every-10000ms", ["q10", "r10"]), ("vm-every-60000ms", ["q60"])])

    def test_victoriametrics_answers_queries_of_two_intervals_from_one_server(self):
        spec, started = self.spec(), []

        def start(args, name, plan_file=None, flags=()):
            started.append(name)
            return FakeServer()

        with tempfile.TemporaryDirectory() as root, \
                mock.patch.object(run_use_case_on_systems, "start_system", start), \
                mock.patch.object(run_use_case_on_systems, "refused_queries", lambda url, queries, at_ms, *rest: {}), \
                mock.patch.object(run_use_case_on_systems, "benchmark_external", lambda *a, **k: None), \
                mock.patch.object(run_use_case_on_systems, "cell_of", harness_cell):
            document, summary = run_use_case_on_systems.run_unplanned(
                argparse.Namespace(speed=None, keep_data=True, query_check_timeout_seconds=60), "victoriametrics", "spec.json", spec, root, None)
            self.assertEqual(sorted(os.listdir(os.path.join(root, "victoriametrics-run", "workloads"))),
                             ["victoriametrics-every-10000ms.json", "victoriametrics-every-60000ms.json"])
        self.assertEqual(started, ["victoriametrics"])
        self.assertEqual([(q["id"], q["evaluations"], "failed" in q) for q in document["queries"]],
                         [("q10", 1, False), ("q60", 1, False), ("r10", 1, False)])
        self.assertEqual((summary["failed"], summary["data writes"]), ({}, 2))

    def test_the_backend_runs_one_data_plane_per_interval_of_a_planning_group(self):
        spec, started = self.spec(), []

        with tempfile.TemporaryDirectory() as root, \
                mock.patch.object(run_use_case_on_systems, "plan_groups",
                                  lambda binary, spec_, arm, workdir, **asked: (
                                      [("plan.json", {}, list(spec_["queries"]))], {})), \
                mock.patch.object(run_use_case_on_systems, "start_backend",
                                  lambda args, spec_, plan, key: FakeServer(data=os.path.join(root, "v"))), \
                mock.patch.object(run_use_case_on_systems, "benchmark_external", ran_in(started)), \
                mock.patch.object(run_use_case_on_systems, "cell_of", harness_cell):
            args = argparse.Namespace(backend_dir=root, speed=None, keep_data=True, joint_plan_timeout=1800,
                                      failure_probability=0.01, system_files=run_use_case_on_systems.SYSTEM_FILES)
            asked, summary, _, unsupported = run_use_case_on_systems.run_planned(
                args, "asapquery-backend", "spec.json", spec, "noraw", root, None)
        self.assertEqual(started, ["noraw-every-10000ms", "noraw-every-60000ms"])
        self.assertEqual([(q["id"], q["evaluations"], "failed" in q) for q in asked["queries"]],
                         [("q10", 1, False), ("q60", 1, False), ("r10", 1, False)])
        self.assertEqual((unsupported, summary["failed"], summary["data writes"]), ({}, {}, 2))


class ReferenceBackendTest(unittest.TestCase):
    def systems(self, root, planned, unplannable):
        def plan_groups_(binary, spec, arm, workdir, **asked):
            members = [q for q in spec["queries"] if q["id"] in planned]
            return ([("plan.json", {}, members)] if members else []), {i: "refused" for i in unplannable}

        def cell_of_(path, engine, workload_, variant):
            with open(os.path.join(path, "workloads", f"{workload_}.json")) as f:
                return ran_result([q["id"] for q in json.load(f)["queries"]]), None

        scored_with = []

        def scored_(args, spec_path, document, exact_path, out):
            scored_with.append(exact_path)
            return document

        patches = [mock.patch.object(run_use_case_on_systems, name, value) for name, value in (
            ("plan_groups", plan_groups_), ("cell_of", cell_of_), ("scored", scored_),
            ("benchmark_external", lambda *a, **k: None),
            ("start_backend", lambda args, spec, plan, key: FakeServer(data=os.path.join(root, "v"))),
            ("start_system", lambda args, name, plan_file=None, flags=(): FakeServer(
                {"url": "http://127.0.0.1:1"}, os.path.join(root, "d"))),
            ("refused_queries", lambda url, queries, at_ms, *rest: {}),
            ("backend_rev", lambda backend_dir: ("8263b22b", None)),
            ("engine_run_record", lambda path, engine: {"harness_version": "0.1.0+fb194821",
                                                        "machine": {"cpu_model": "Test CPU"}}))]
        for patch in patches:
            patch.start()
            self.addCleanup(patch.stop)
        return scored_with

    def args(self, root):
        return argparse.Namespace(reference="asapquery-backend", candidate="victoriametrics", backend_dir=root,
                                  data_root="d", speed=None, keep_data=True, arm=None,
                                  trials=1, asapbench="asapbench", benchmark_setting=[], max_core_busy=0.1, joint_plan_timeout=1800,
                                  failure_probability=0.01, query_check_timeout_seconds=60,
                                  system_files={key: run_use_case_on_systems.SYSTEM_FILES[key]
                                                for key in ("asapquery-backend", "victoriametrics")})

    def test_a_spec_runs_with_the_backend_as_reference_and_is_scored_against_its_answers(self):
        spec = {"name": "x", "start_ms": 0, "duration_ms": 1000, "metrics": [], "queries": [text_query("q1")]}
        with tempfile.TemporaryDirectory() as root:
            scored_with = self.systems(root, {"q1"}, set())
            with mock.patch("sys.stderr"):
                run_use_case_on_systems.run_spec_trial(self.args(root), os.path.join(root, "spec.json"), spec, "x",
                                                       root)
            self.assertEqual(scored_with, [os.path.join(root, "asapquery-backend.json")])
            with open(os.path.join(root, "victoriametrics-summary.json")) as f:
                report = json.load(f)
            self.assertEqual(report["per query"]["q1"]["ASAPQuery-backend"]["evaluations"], 1)
            self.assertTrue(report["per query"]["q1"]["VictoriaMetrics"]["supported"])
            self.assertEqual((report["harness_version"], report["machine"]),
                             ("0.1.0+fb194821", {"cpu_model": "Test CPU"}))

    def test_the_harness_version_and_machine_come_from_the_newest_engine_run_record(self):
        with tempfile.TemporaryDirectory() as root:
            self.assertEqual(run_use_case_on_systems.engine_run_record(root, "victoriametrics"), {})
            results = os.path.join(root, "results", "victoriametrics")
            os.makedirs(results)
            for stamp, version in (("20261130T010000.000Z", "old"), ("20261130T020000.000Z", "new")):
                with open(os.path.join(results, f"engine-run-{stamp}.json"), "w") as f:
                    json.dump({"harness_version": version, "machine": {"cpu_model": version}}, f)
            record = run_use_case_on_systems.engine_run_record(root, "victoriametrics")
            self.assertEqual(run_use_case_on_systems.harness_fields(None, record, {"harness_version": "other"}),
                             {"harness_version": "new", "machine": {"cpu_model": "new"}})

    def test_a_query_the_backend_cannot_plan_is_in_its_answers_as_unsupported(self):
        spec = {"name": "x", "start_ms": 0, "duration_ms": 1000, "metrics": [],
                "queries": [text_query("q1"), text_query("q2")]}
        with tempfile.TemporaryDirectory() as root:
            self.systems(root, {"q1"}, {"q2"})
            with mock.patch("sys.stderr"):
                reference, _, _, unsupported = run_use_case_on_systems.run_reference(
                    self.args(root), "spec.json", spec, root, "truth.json")
            self.assertEqual([q["id"] for q in reference["queries"]], ["q1", "q2"])
            self.assertEqual((reference["queries"][1]["unsupported"], unsupported), ("refused", {"q2": "refused"}))
            truth = {"queries": [{"id": "q1", "answers": []}, {"id": "q2", "answers": answers((2.0, 0.0))}]}
            exact, sources = merged_exact(reference, truth, "ASAPQuery-backend")
            self.assertEqual(exact["queries"][1]["answers"][0]["value"], 2.0)
            self.assertIn("does not support", sources["q2"])
            report = run_use_case_on_systems.query_report(
                spec, reference, {"queries": [{"id": "q1", "costs": []}, {"id": "q2", "costs": []}]}, {}, {},
                ("ASAPQuery-backend", "VictoriaMetrics"))
            self.assertEqual(report["q2"]["ASAPQuery-backend"]["unsupported"], "refused")

    def test_a_backend_that_plans_nothing_is_a_reference_of_unsupported_queries(self):
        spec = {"name": "x", "start_ms": 0, "duration_ms": 1000, "metrics": [], "queries": [text_query("q1")]}
        with tempfile.TemporaryDirectory() as root:
            self.systems(root, set(), {"q1"})
            reference, _, _, _ = run_use_case_on_systems.run_reference(self.args(root), "spec.json", spec, root,
                                                                       None)
            self.assertEqual(reference["queries"], [run_use_case_on_systems.unsupported_query(spec["queries"][0],
                                                                                              "refused")])

    def test_a_query_the_candidate_backend_cannot_plan_is_in_no_instance_and_has_no_cost_rows(self):
        spec = {"name": "x", "start_ms": 0, "duration_ms": 1000, "metrics": [],
                "queries": [text_query("q1"), text_query("q2")]}
        args = argparse.Namespace(**{**vars(self.args("")), "reference": "victoriametrics",
                                     "candidate": "asapquery-backend"})
        with tempfile.TemporaryDirectory() as root:
            self.systems(root, {"q1"}, {"q2"})
            args.backend_dir = root
            with mock.patch("sys.stderr"), mock.patch.object(run_use_case_on_systems, "describe_backend_plan",
                                                             lambda plan, promql: "exact (0 materialized views)"):
                run_use_case_on_systems.run_spec_trial(args, os.path.join(root, "spec.json"), spec, "x", root)
                approx, _, _, unsupported = run_use_case_on_systems.run_system(
                    args, "asapquery-backend", "spec.json", spec, "noraw", root, "exact.json")
            with open(os.path.join(root, "noraw-summary.json")) as f:
                report = json.load(f)
            self.assertEqual(report["ASAPQuery-backend instances"], [["q1"]])
            self.assertEqual(report["supported by ASAPQuery-backend"], 1)
            self.assertEqual(report["per query"]["q2"]["ASAPQuery-backend"], {"supported": False, "reason": "refused"})
            self.assertEqual(([q["id"] for q in approx["queries"]], unsupported), (["q1"], {"q2": "refused"}))
            timed = [{"time": 1000, "series_returned": 1, "query_seconds": 0.001}]
            exact = {"use_case": "x", "queries": [{"id": i, "unit": "s", "answers": [], "costs": timed}
                                                  for i in ("q1", "q2")]}
            case = {"signal": lambda query: "s", "split": {}, "supported_rules": lambda rows, planned: []}
            apply_rules.write_systems_arm(os.path.join(root, "data"), case, "r", exact, approx, unsupported, {},
                                          spec, "ASAPQuery-backend")
            with open(os.path.join(root, "data", "runs", "r", "low_level.json")) as f:
                self.assertEqual({(r["labels"]["query"], r["labels"]["arm"]) for r in json.load(f)},
                                 {("q1", "approx"), ("q1", "exact")})


class QueryTextCandidateTest(unittest.TestCase):
    systems, args = ReferenceBackendTest.systems, ReferenceBackendTest.args

    def test_two_victoriametrics_files_are_run_and_reported_under_their_file_names(self):
        spec = {"name": "x", "start_ms": 0, "duration_ms": 1000, "metrics": [], "queries": [text_query("q1")]}
        files = run_use_case_on_systems.SYSTEM_FILES
        with tempfile.TemporaryDirectory() as root:
            args = argparse.Namespace(**{**vars(self.args(None)), "reference": "vm-1", "candidate": "vm-2",
                                         "adapters": {"vm-1": "victoriametrics", "vm-2": "victoriametrics"},
                                         "system_files": {"vm-1": files["victoriametrics"],
                                                          "vm-2": files["victoriametrics"]}})
            self.systems(root, set(), set())
            with mock.patch("sys.stderr"):
                run_use_case_on_systems.run_spec_trial(args, os.path.join(root, "spec.json"), spec, "x", root)
            with open(os.path.join(root, "vm-2-summary.json")) as f:
                report = json.load(f)
        self.assertEqual((report["reference"], report["candidate"]),
                         ("VictoriaMetrics (vm-1)", "VictoriaMetrics (vm-2)"))
        self.assertEqual(report["system files"]["VictoriaMetrics (vm-2)"]["file"], files["victoriametrics"])
        self.assertEqual(report["settings"]["query_check_timeout_seconds"], 60)
        self.assertIsNone(report["backend_rev"])

    def test_asapquery_is_planned_from_the_workload_file_and_started_with_the_plan(self):
        spec = {"name": "x", "start_ms": 0, "duration_ms": 1000,
                "metrics": [{"name": "m", "series": [{"labels": {"vm": "a"}}], "label_from_value": "client"}],
                "queries": [{**text_query("q1"), "evaluation_interval_ms": 500}]}
        started, planned = [], []
        with tempfile.TemporaryDirectory() as root:
            args = argparse.Namespace(**{**vars(self.args(None)), "candidate": "asapquery"})
            self.systems(root, set(), set())
            with mock.patch.object(run_use_case_on_systems, "start_system",
                                   lambda args, name, plan_file=None: started.append((name, plan_file))
                                   or FakeServer({"url": "http://127.0.0.1:1"}, os.path.join(root, "d"))), \
                    mock.patch.object(run_use_case_on_systems, "system_bench", lambda *a: "/install"), \
                    mock.patch.object(run_use_case_on_systems.asapquery_system, "plan",
                                      lambda own, described, labels, out: planned.append((described, labels))
                                      or ("planned", {"q1": "planned"})):
                document, summary = run_use_case_on_systems.run_unplanned(args, "asapquery", "s.json", spec, root, None)
        self.assertEqual(started, [("asapquery", "planned")])
        (described, labels), = planned
        self.assertEqual((labels, described["queries"][0]["evaluation_times_ms"]),
                         ({"m": ["client", "vm"]}, [500, 1000]))
        self.assertEqual((document["system"], summary["planner decisions"]), ("ASAPQuery", {"q1": "planned"}))


class SettingsTest(unittest.TestCase):
    def test_the_failure_probability_reaches_the_planner_workload_and_the_records(self):
        spec = {**SPEC, "queries": [QUERY]}
        with tempfile.TemporaryDirectory() as root:
            plan_groups(["false"], spec, "noraw-eps0.05", root,
                        failure_probability=0.2)
            with open(os.path.join(root, "noraw-eps0.05-workload.json")) as f:
                query, = json.load(f)["query_workload"]["repeating_queries"]
        self.assertEqual(query["requirements"]["accuracy"]["failure_probability"], 0.2)
        args = argparse.Namespace(candidate="asapquery-backend", failure_probability=0.2)
        self.assertEqual(run_use_case_on_systems.arm_details(args, "noraw-eps0.05")["failure_probability"], 0.2)

    def test_runs_of_other_systems_have_names_of_their_own(self):
        for reference, candidate, name in (
                ("victoriametrics", "asapquery-backend", "systems-bulk"),
                ("asapquery", "asapquery-backend", "systems-bulk-against-asapquery"),
                ("asapquery-backend", "victoriametrics", "systems-bulk"),
                ("asapdb", "asapquery-backend", "systems-bulk-against-asapdb"),
                ("victoriametrics", "asapdb", "systems-bulk-of-asapdb"),
                ("asapquery-backend", "asapdb", "systems-bulk-of-asapdb-against-asapquery-backend")):
            args = argparse.Namespace(reference=reference, candidate=candidate,
                                      adapters={"asapdb": "asapquery-backend"})
            self.assertEqual(run_use_case_on_systems.systems_name(args, "bulk"), name)


class SavedAnswersTest(unittest.TestCase):
    def test_each_arm_saves_its_answers_and_a_record_that_apply_rules_reads(self):
        answer = {"time": 60000, "series": {}, "value": 1.0}
        timed = [{"time": 60000, "series_returned": 1, "query_seconds": 0.001}]
        document = {"use_case": "x", "queries": [{"id": "q1", "unit": "s", "answers": [answer], "costs": timed}]}
        spec = {"name": "x", "start_ms": 0, "duration_ms": 1000, "metrics": [], "queries": [text_query("q1")]}
        summary = {"cpu seconds": None}
        case = {"signal": lambda query: "s", "split": {}, "dashboard": "d",
                "derive": lambda rows, planned, policy, widen: [], "parameters": {"limit": 1.0}}
        with tempfile.TemporaryDirectory() as root, mock.patch("sys.stderr"), \
                mock.patch.object(apply_rules.cases, "load", lambda: {"x": argparse.Namespace(
                    PARAMETERS={"limit": Parameter(1.0, "a limit")}, case=lambda p: {**case, "parameters": p})}), \
                mock.patch.object(run_use_case_on_systems, "run_reference",
                                  lambda *a: (document, summary, {}, {})), \
                mock.patch.object(run_use_case_on_systems, "run_system",
                                  lambda *a: (document, summary, {}, {})), \
                mock.patch.object(run_use_case_on_systems, "backend_rev", lambda directory: (None, None)):
            spec_path = os.path.join(root, "spec.json")
            with open(spec_path, "w") as f:
                json.dump(spec, f)
            data = os.path.join(root, "data")
            args = argparse.Namespace(benchmark_setting=[], reference="victoriametrics", candidate="asapquery-backend", backend_dir="/b",
                                      use_case="x", speed=None, grafana_data=data, failure_probability=0.01,
                                      max_core_busy=0.1, joint_plan_timeout=1800, query_check_timeout_seconds=60,
                                      system_files={"victoriametrics": spec_path})
            run_use_case_on_systems.run_case_trial(args, case, ["noraw"], spec_path, spec, "ucx-systems-bulk", root,
                                                   document, None, 1)
            with open(os.path.join(root, "rules", "ucx-systems-bulk-noraw.json")) as f:
                record = json.load(f)
            self.assertEqual((record["exact"], record["approx"], record["candidate"], record["spec"]),
                             ("exact.json", "noraw.candidate.json", "ASAPQuery-backend", spec_path))
            with open(os.path.join(root, "noraw.candidate.json")) as f:
                self.assertEqual(json.load(f), document)
            with open(os.path.join(data, "runs", "index.json")) as f:
                written = json.load(f)
            self.assertEqual([e["run_id"] for e in written], ["ucx-systems-bulk-noraw"])
            self.assertEqual((written[0]["details"]["rule_parameters"], record["rule_parameters"]),
                             ({"limit": 1.0}, {"limit": 1.0}))
            again = os.path.join(root, "again")
            apply_rules.main([root, "--grafana-data", again])
            with open(os.path.join(again, "runs", "index.json")) as f:
                self.assertEqual(json.load(f), written)
            apply_rules.apply_record(os.path.join(root, "rules", "ucx-systems-bulk-noraw.json"), again,
                                     {"limit": 2.0})
            with open(os.path.join(again, "runs", "index.json")) as f:
                changed = {e["run_id"]: e["details"] for e in json.load(f)}["ucx-systems-bulk-noraw-limit-2"]
            self.assertEqual((changed["rule_parameters"], changed["arm_name"]), ({"limit": 2.0}, "noraw-limit-2"))


class TrialsTest(unittest.TestCase):
    def test_runs_after_the_first_are_named_as_run_use_case_names_them(self):
        self.assertEqual(trial_name("uc1-systems-bulk-noraw-eps0.05", 1), "uc1-systems-bulk-noraw-eps0.05")
        self.assertEqual(trial_name("uc1-systems-bulk-noraw-eps0.05", 3), "uc1-systems-bulk-noraw-eps0.05-trial3")
        self.assertEqual(trial_name("uc1-systems-bulk-noraw-eps0.05", 3),
                         apply_rules.run_name("uc1-systems-bulk", "noraw-eps0.05", 3, "plain"))

    def test_at_least_one_trial(self):
        with self.assertRaises(SystemExit), mock.patch("sys.stderr"):
            run_use_case_on_systems.main(["5", "--trials", "0"])



class ClusterReferenceTest(unittest.TestCase):
    def test_the_cluster_answers_through_its_select_entry_point(self):
        deployment = {"tenant": 2, "storage_nodes": [{"name": "s", "url": "http://10.0.0.1:8482"}],
                      "insert_entry_points": [{"name": "i", "url": "http://10.0.0.2:8480"}],
                      "select_entry_points": [{"name": "east", "url": "http://10.0.0.2:8481", "scopes": ["east"]},
                                              {"name": "all", "url": "http://10.0.0.2:8491/"}]}
        with tempfile.TemporaryDirectory() as directory:
            path = os.path.join(directory, "cluster.json")
            with open(path, "w") as f:
                json.dump(deployment, f)
            self.assertEqual(run_use_case_on_systems.cluster_select_base(path, "east"),
                             "http://10.0.0.2:8481/select/2/prometheus")
            self.assertEqual(run_use_case_on_systems.cluster_select_base(path),
                             "http://10.0.0.2:8491/select/2/prometheus")
            started = FakeServer({"deployment": path})
            with mock.patch.object(run_use_case_on_systems, "start_system",
                                   lambda args, name, plan_file=None, flags=(): started):
                server, data, base = run_use_case_on_systems.query_text_server(argparse.Namespace(), "victoriametrics")
            self.assertIs(server, started)
            self.assertIsNone(data)
            self.assertEqual(base, "http://10.0.0.2:8491/select/2/prometheus")


if __name__ == "__main__":
    unittest.main()
