#!/usr/bin/env python3

import json
import os
import tempfile
import unittest
from unittest import mock

import run_use_case
import run_use_case_on_systems
from run_use_case_on_systems import (answered_query, backend_arms, backend_commit, backend_rev, cell_of,
                                     describe_backend_plan, evaluation_counts, harness_measurements, latency,
                                     merged_exact, merged_groups, pinned_backend_commit, plan_groups, run_directory,
                                     trial_name, truth_errors, workload, workload_name)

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


def arm_result(cpu_source, cpu_ns, memory, marks=()):
    job = {"marks": list(marks)}
    return {"cpu_source": cpu_source, "server_cpu_ns_whole_arm": cpu_ns, "server_memory_after": memory,
            "ingest": [job], "evaluate": [job]}


class HarnessMeasurementsTest(unittest.TestCase):
    def test_a_cgroup_server_adds_up_its_cells(self):
        memory = {"current_bytes": 100, "anon_bytes": 0, "file_bytes": 0, "lifetime_peak_bytes": 300}
        out = harness_measurements([arm_result("cgroup /g/cpu.stat", 2_000_000_000, memory),
                                    None,
                                    arm_result("cgroup /g/cpu.stat", 500_000_000,
                                               {**memory, "current_bytes": 150, "lifetime_peak_bytes": 400})])
        self.assertEqual(out, {"cpu and memory": "cgroup /g/cpu.stat", "cpu seconds": 2.5,
                               "peak resident bytes": 400, "resident bytes at end": 150,
                               "harness thread pinned": True})

    def test_a_server_without_a_group_is_not_measured(self):
        out = harness_measurements([arm_result("not measured", None, None, ["NotPinned", "IdleNotChecked"])])
        self.assertEqual(out, {"cpu and memory": "not measured", "cpu seconds": None, "peak resident bytes": None,
                               "resident bytes at end": None, "harness thread pinned": False})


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


class LatencyTest(unittest.TestCase):
    def test_unsupported_queries_are_left_out(self):
        document = {"queries": [{"id": "a", "costs": [{"query_seconds": s} for s in (0.001, 0.002, 0.003)]},
                                {"id": "b", "unsupported": "x", "costs": [{"query_seconds": 9.0}]}]}
        out = latency(document)
        self.assertAlmostEqual(out["mean query ms"], 2.0)
        self.assertAlmostEqual(out["median query ms"], 2.0)
        self.assertEqual(out["evaluations"], 3)

    def test_failed_evaluations_are_left_out(self):
        document = {"queries": [{"id": "a", "costs": [{"query_seconds": 0.001, "series_returned": 2},
                                                      {"query_seconds": 5.0, "series_returned": None}]}]}
        self.assertEqual(latency(document)["evaluations"], 1)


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


def planner(unplannable, conflicts):
    def control_plane(binary, spec, queries, arm, workdir, name, calls=None):
        ids = {q["id"] for q in queries}
        if ids & unplannable:
            return None, "unsupported"
        if any(pair <= ids for pair in conflicts):
            return None, "not together"
        return f"{name}-plan.json", {"ids": sorted(ids)}
    return control_plane


def spec_of(*ids):
    return {"queries": [{"id": i} for i in ids]}


class PlanGroupsTest(unittest.TestCase):
    def groups(self, spec, unplannable=(), conflicts=()):
        with mock.patch.object(run_use_case_on_systems, "control_plane",
                               planner(set(unplannable), [set(c) for c in conflicts])):
            groups, unsupported = plan_groups("cp", spec, "noraw", "/tmp")
        return [[q["id"] for q in members] for _, _, members in groups], unsupported

    def test_one_group_when_everything_plans_together(self):
        self.assertEqual(self.groups(spec_of("a", "b", "c")), ([["a", "b", "c"]], {}))

    def test_unplannable_queries_are_recorded_and_the_rest_plan_alone(self):
        groups, unsupported = self.groups(spec_of("a", "b", "c"), unplannable={"b"})
        self.assertEqual(groups, [["a"], ["c"]])
        self.assertEqual(unsupported, {"b": "unsupported"})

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
                                 for i in ids]}
            return asked, {"cpu seconds": cpu, "peak resident bytes": peak, "failed evaluations": {}}
        asked, summary = merged_groups(spec_of("a", "b", "c"), [ran(["c"], 1.0, 10), ran(["a", "b"], 2.0, 30)])
        self.assertEqual([q["id"] for q in asked["queries"]], ["a", "b", "c"])
        self.assertEqual([g["queries"] for g in asked["groups"]], [["c"], ["a", "b"]])
        self.assertEqual(summary["instances"], 2)
        self.assertEqual(summary["cpu seconds"], 3.0)
        self.assertEqual(summary["peak resident bytes"], 30)
        self.assertEqual(summary["evaluations"], 3)

    def test_one_group_is_returned_unchanged(self):
        only = ({"queries": []}, {"cpu seconds": 1.0})
        self.assertIs(merged_groups(spec_of(), [only]), only)


class EvaluationCountsTest(unittest.TestCase):
    def test_empty_and_failed_evaluations(self):
        query = {"evaluations": 3, "failed_evaluations": 1,
                 "costs": [{"series_returned": 0}, {"series_returned": 2}, {"series_returned": None}]}
        self.assertEqual(evaluation_counts(query),
                         {"evaluations": 3, "failed evaluations": 1, "empty evaluations": 1})


class BenchmarkExternalTest(unittest.TestCase):
    def test_each_query_is_its_own_workload_of_the_spec(self):
        spec = {"name": "uc", "start_ms": 0, "duration_ms": 60000, "seed": 1, "metrics": [],
                "queries": [QUERY, {**QUERY, "id": "p99 canary"}]}
        with tempfile.TemporaryDirectory() as root:
            path = os.path.join(root, "run")
            names = run_directory(path, spec, spec["queries"], "noraw-eps0.05")
            self.assertEqual(names, {"p95": "p95", "p99 canary": "p99-canary"})
            with open(os.path.join(path, "workloads", "p99-canary.json")) as f:
                written = json.load(f)
            self.assertEqual((written["name"], [q["id"] for q in written["queries"]]), ("p99-canary", ["p99 canary"]))
            self.assertEqual(written["seed"], 1)
            with open(os.path.join(path, "plans", "noraw-eps0.05", "variant.json")) as f:
                self.assertEqual(json.load(f), {"substitutions_allowed": True, "plans": False})
            self.assertEqual(sorted(os.listdir(path)), ["data", "plans", "results", "workloads"])

    def test_a_cell_gives_its_result_or_why_it_did_not_run(self):
        with tempfile.TemporaryDirectory() as path:
            results = os.path.join(path, "results", "victoriametrics")
            os.makedirs(results)
            for name, outcome in (("a", "Ran"), ("b", {"NotRun": {"error": "query b: unsupported"}})):
                with open(os.path.join(results, f"{name}__v.cell.json"), "w") as f:
                    json.dump({"engine": "victoriametrics", "workload": name, "variant": "v", "outcome": outcome}, f)
            with open(os.path.join(results, "a__v.json"), "w") as f:
                json.dump({"answers": []}, f)
            self.assertEqual(cell_of(path, "victoriametrics", "a", "v"), ({"answers": []}, None))
            self.assertEqual(cell_of(path, "victoriametrics", "b", "v"), (None, "query b: unsupported"))

    def test_an_arm_result_becomes_answers_and_per_evaluation_costs(self):
        result = {"answers": [[60000, {"p95": [[{"host": "a"}, 2.0], [{"host": "b"}, None]]}],
                              [120000, {"p95": []}]],
                  "evaluate": [{"median": {"wall_ns": 2_000_000}}, {"median": {"wall_ns": 1_000_000}}]}
        self.assertEqual(answered_query({**QUERY, "threshold": 3000}, result)["threshold"], 3000.0)
        self.assertIsInstance(answered_query({**QUERY, "threshold": 3000}, result)["threshold"], float)
        query = answered_query({**QUERY, "unit": "s", "threshold": 1.5}, result)
        self.assertEqual(query["answers"], [{"time": 60000, "series": {"host": "a"}, "value": 2.0}])
        self.assertEqual(query["not_finite_answers"], 1)
        self.assertEqual(query["costs"], [{"time": 60000, "query_seconds": 0.002, "series_returned": 2},
                                          {"time": 120000, "query_seconds": 0.001, "series_returned": 0}])
        self.assertEqual((query["promql"], query["unit"], query["threshold"], query["evaluations"]),
                         ("quantile_over_time(0.95, cpu[5m])", "s", 1.5, 2))
        self.assertEqual(workload_name("a/b__c"), "a-b_c")
        self.assertEqual(workload_name("top10_clients"), "top10_clients")


class BackendPinTest(unittest.TestCase):
    def build(self, root, commit):
        os.makedirs(os.path.join(root, "target", "release"))
        with open(os.path.join(root, "build.txt"), "w") as f:
            f.write(f"commit {commit}\nrustc rustc 1.100.0\n")
        return os.path.join(root, "target", "release")

    def test_the_pin_is_the_commit_the_backend_script_builds(self):
        with open(run_use_case_on_systems.BACKEND_PIN_SCRIPT) as f:
            self.assertIn(f"commit={pinned_backend_commit()}\n", f.read())

    def test_a_build_of_the_pinned_commit_runs_and_another_is_refused(self):
        pinned = pinned_backend_commit()
        with tempfile.TemporaryDirectory() as root:
            binaries = self.build(os.path.join(root, "pinned"), pinned)
            self.assertEqual(backend_commit(binaries), pinned)
            self.assertEqual(backend_rev(binaries), (pinned[:8], None))
            other = self.build(os.path.join(root, "other"), "0" * 40)
            args = run_use_case_on_systems.argparse.Namespace(reference="victoriametrics",
                                                              candidate="asapquery-backend", backend_dir=other)
            parser = run_use_case_on_systems.argparse.ArgumentParser()
            with self.assertRaises(SystemExit), mock.patch("sys.stderr"):
                run_use_case_on_systems.check_backend_pin(parser, args)
            run_use_case_on_systems.check_backend_pin(parser, run_use_case_on_systems.argparse.Namespace(
                reference="victoriametrics", candidate="asapquery-backend", backend_dir=binaries))


class TrialsTest(unittest.TestCase):
    def test_runs_after_the_first_are_named_as_run_use_case_names_them(self):
        self.assertEqual(trial_name("uc1-systems-bulk-noraw-eps0.05", 1), "uc1-systems-bulk-noraw-eps0.05")
        self.assertEqual(trial_name("uc1-systems-bulk-noraw-eps0.05", 3), "uc1-systems-bulk-noraw-eps0.05-trial3")
        self.assertEqual(trial_name("uc1-systems-bulk-noraw-eps0.05", 3),
                         run_use_case.run_name("uc1-systems-bulk", "noraw-eps0.05", 3, "plain"))

    def test_at_least_one_trial(self):
        with self.assertRaises(SystemExit), mock.patch("sys.stderr"):
            run_use_case_on_systems.main(["5", "--trials", "0"])


if __name__ == "__main__":
    unittest.main()
