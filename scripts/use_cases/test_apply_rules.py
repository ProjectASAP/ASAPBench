#!/usr/bin/env python3

import json
import math
import os
import tempfile
import unittest
from unittest import mock

import apply_rules
import bounds
import run_use_case
from approx_rows import read_index, row
from cases.uc4_canary_release import stage2 as uc4_stage2
from rollout import rollout_errors
from apply_rules import measurement_of, rank_errors, relative_errors, stage1


def query(id_, answers, costs=(), planning_ms=None):
    return {"id": id_, "answers": answers, "costs": list(costs), "plan": {"planning_ms": planning_ms}}


def answer(time, value, exact_plan):
    return {"time": time, "series": {"__name__": "m", "version": "canary"}, "value": value,
            "exact_plan": exact_plan}


class ExactPlanErrorsTest(unittest.TestCase):
    def test_one_row_per_answer_scored_against_the_exact_plan(self):
        approx = query("p99", [answer(1000, 1.1, {"relative_error": 0.1, "rank_error": 0.005}),
                               answer(2000, 1.0, {"relative_error": 0.0, "rank_error": 0.0})])
        rows = rank_errors("r1", "uc", "sig", approx)
        self.assertEqual([(r["time"], r["value"]) for r in rows], [(1000, 0.005), (2000, 0.0)])
        self.assertEqual(rows[0]["labels"], {"use_case": "uc", "signal": "sig", "query": "p99", "version": "canary"})
        self.assertEqual([r["value"] for r in relative_errors("r1", "uc", "sig", approx)], [0.1, 0.0])

    def test_answers_without_a_score_give_no_rows(self):
        plain = query("avg", [{"time": 1000, "series": {}, "value": 1.0},
                              answer(2000, 1.0, {"relative_error": 0.0})])
        self.assertEqual(rank_errors("r1", "uc", "sig", plain), [])
        self.assertEqual(len(relative_errors("r1", "uc", "sig", plain)), 1)

    def test_a_miss_against_an_exact_zero_is_an_unbounded_error(self):
        approx = query("ratio", [answer(1000, 0.5, {"relative_error": None}),
                                 answer(2000, 1.1, {"relative_error": 0.1})])
        self.assertEqual([r["value"] for r in relative_errors("r1", "uc", "sig", approx)], [math.inf, 0.1])


class Stage1Test(unittest.TestCase):
    def test_error_against_target_and_cost(self):
        exact = query("p99", [{"time": 1000, "series": {"__name__": "m", "version": "canary"}, "value": 1.0}],
                      [{"refresh_seconds": 0.0, "samples_ingested": 0, "query_seconds": 0.01,
                        "compile_seconds": 0.001, "samples_read_at_query": 500, "state_bytes": 0}], 20.0)
        approx = query("p99", [answer(1000, 1.1, {"relative_error": 0.1, "rank_error": 0.005})],
                       [{"refresh_seconds": 0.5, "samples_ingested": 1000, "query_seconds": 0.002,
                         "compile_seconds": 0.0005, "samples_read_at_query": 0, "state_bytes": 4096}], 300.0)
        derived = [row(t, "low_level", "r1", {"query": "p99"}, "rank_error", e, "rank")
                   for t, e in ((1000, 0.002), (2000, 0.02))]
        out = stage1({"max_error": 0.01, "failure_probability": 0.01}, exact, approx, derived)
        self.assertEqual((out["error metric"], out["max error"], out["evaluations"], out["evaluations over target"]),
                         ("rank_error", 0.02, 2, 1))
        self.assertEqual((out["insert samples per second"], out["peak state bytes"]), (2000.0, 4096))
        self.assertAlmostEqual(out["mean query ms"], 2.0)
        self.assertEqual((out["exact insert samples per second"], out["exact mean samples read at query"]),
                         (None, 500))
        self.assertEqual((out["peak raw sample bytes read at query"],
                          out["exact peak raw sample bytes read at query"]), (0, 8000))
        self.assertEqual((out["planning ms"], out["exact planning ms"]), (300.0, 20.0))
        self.assertAlmostEqual(out["exact mean compile ms"], 1.0)


    def test_an_unbounded_error_counts_as_over_the_target(self):
        exact = query("ratio", [])
        approx = query("ratio", [answer(1000, 0.5, {"relative_error": None})])
        derived = [row(t, "low_level", "r1", {"query": "ratio"}, "relative_error", e, "ratio")
                   for t, e in ((1000, math.inf), (2000, 0.02))]
        out = stage1({"max_error": 0.05, "failure_probability": 0.01}, exact, approx, derived)
        self.assertEqual((out["max error"], out["evaluations"], out["evaluations over target"]), (math.inf, 2, 1))


class RolloutErrorsTest(unittest.TestCase):
    def test_max_error_of_each_query_over_the_rollout_checks(self):
        derived = [row(t, "app_state", "r1", {"app": "a", "signal": rule}, "check", "passed", "state")
                   for rule, times in (("one", range(4)), ("other", (0, 3))) for t in times]
        derived += [row(t, "fidelity_event", "r1",
                        {"signal": rule, "rollout": n, "exact": "promote", "approx": approx}, "rollout", outcome,
                        "outcome")
                    for rule, t, n, approx, outcome in (("one", 0, "1", "rollback", "false_positive"),
                                                        ("one", 2, "2", "promote", "true_negative"),
                                                        ("other", 0, "1", "promote", "true_negative"))]
        errors = [row(t, "low_level", "r1", {"query": q}, "rank_error", e, "rank")
                  for q, values in (("canary", (0.1, 0.3, 0.2, 0.0)), ("stable", (0.0, 0.0, 0.0, 0.4)))
                  for t, e in enumerate(values)]
        rules = {"one": {"checks": 2, "queries": ("canary", "stable")}, "other": {"checks": 2, "queries": ("canary",)}}
        found = rollout_errors(derived, errors, rules)
        self.assertEqual([(r["rule"], r["rollout"], r["outcome"], r["max error"]) for r in found],
                         [("one", 1, "false_positive", {"canary": 0.3, "stable": 0.0}),
                          ("one", 2, "true_negative", {"canary": 0.2, "stable": 0.4}),
                          ("other", 1, "true_negative", {"canary": 0.1})])


    def test_success_rate_uses_its_relative_error(self):
        derived = [row(0, "app_state", "r1", {"signal": "argo_rollouts"}, "check", "passed", "state"),
                   row(0, "fidelity_event", "r1", {"signal": "argo_rollouts", "rollout": "1", "exact": "promote",
                                                   "approx": "promote"}, "rollout", "true_negative", "outcome")]
        derived += [row(0, "low_level", "r1", {"query": q}, "relative_error", e, "ratio")
                    for q, e in (("success_rate_canary", 0.02), ("p99_canary", 0.5))]
        errors = [row(0, "low_level", "r1", {"query": "p99_canary"}, "rank_error", 0.001, "rank")]
        found = [r for r in uc4_stage2(derived, errors) if r["rule"] == "argo_rollouts"]
        self.assertEqual([r["max error"] for r in found], [{"success_rate_canary": 0.02}])


def files(root):
    out = {}
    for folder, _, names in os.walk(root):
        for name in names:
            with open(os.path.join(folder, name), "rb") as f:
                out[os.path.relpath(os.path.join(folder, name), root)] = f.read()
    return out


def canary_document(values, exact=None):
    queries = []
    for q, series in values.items():
        answers = []
        for i, v in enumerate(series):
            a = {"time": 60_000 * (i + 1), "series": {"version": "canary"}, "value": v}
            if exact is not None:
                a["exact_plan"] = {"relative_error": abs(v - exact[q][i]) / exact[q][i]}
            answers.append(a)
        queries.append({"id": q, "promql": q, "unit": "s", "threshold": None,
                        "plan": {"sketches": [], "materialized_views": [], "planning_ms": 1.0}, "answers": answers})
    return {"use_case": "canary_release", "planner_rev": "r", "arm": {"max_error": 0.01, "failure_probability": 0.01},
            "queries": queries}


EXACT = {"p99_canary": [0.3] * 60 + [0.52] * 40, "p95_canary": [0.2] * 100, "p99_stable": [0.29] * 100,
         "success_rate_canary": [0.999] * 70 + [0.96] * 30}
APPROX = {"p99_canary": [0.31] * 60 + [0.49] * 40, "p95_canary": [0.21] * 100, "p99_stable": [0.28] * 100,
          "success_rate_canary": [0.998] * 70 + [0.94] * 30}


class SavedAnswersTest(unittest.TestCase):
    def test_a_record_of_saved_answers_writes_what_the_rules_write_on_the_answers_themselves(self):
        exact, approx = canary_document(EXACT), canary_document(APPROX, EXACT)
        with tempfile.TemporaryDirectory() as root:
            spec = os.path.join(root, "spec.json")
            for name, value in (("spec.json", {"metrics": [], "queries": []}), ("uc4-exact.json", exact),
                                ("uc4-noraw-eps0.01.json", approx)):
                with open(os.path.join(root, name), "w") as f:
                    json.dump(value, f)
            record = apply_rules.save_record(root, "uc4-noraw-eps0.01", {
                "answers_from": apply_rules.IN_PROCESS, "use_case": "4", "prefix": "uc4", "arm": "noraw-eps0.01",
                "trial": 1, "policies": [bounds.PLAIN, bounds.BOUND], "spec": spec, "exact": "uc4-exact.json",
                "approx": "uc4-noraw-eps0.01.json"})
            self.assertEqual(record, os.path.join(root, "rules", "uc4-noraw-eps0.01.json"))
            with mock.patch("sys.stderr"):
                apply_rules.main([root, "--grafana-data", os.path.join(root, "saved")])
                apply_rules.write_arm(os.path.join(root, "direct"), apply_rules.USE_CASES["4"], "uc4",
                                      "noraw-eps0.01", exact, approx, 1, bounds.PLAIN, None,
                                      {"metrics": [], "queries": []})
            self.assertEqual(files(os.path.join(root, "saved")), files(os.path.join(root, "direct")))
            self.assertEqual([e["run_id"] for e in read_index(os.path.join(root, "saved"))], ["uc4-noraw-eps0.01"])

    def test_changed_rule_parameters_get_a_run_of_their_own_and_are_recorded(self):
        exact, approx = canary_document(EXACT), canary_document(APPROX, EXACT)
        with tempfile.TemporaryDirectory() as root, mock.patch("sys.stderr"):
            for name, value in (("spec.json", {"metrics": [], "queries": []}), ("exact.json", exact),
                                ("approx.json", approx)):
                with open(os.path.join(root, name), "w") as f:
                    json.dump(value, f)
            apply_rules.save_record(root, "uc4-noraw-eps0.01", {
                "answers_from": apply_rules.IN_PROCESS, "use_case": "4", "prefix": "uc4", "arm": "noraw-eps0.01",
                "trial": 1, "policies": [bounds.PLAIN], "spec": os.path.join(root, "spec.json"),
                "exact": "exact.json", "approx": "approx.json"})
            data = os.path.join(root, "data")
            apply_rules.main([root, "--grafana-data", data])
            apply_rules.main([root, "--grafana-data", data, "--rule-parameter", "max_p99=0.48"])
            runs = {e["run_id"]: e["details"] for e in read_index(data)}
            self.assertEqual(sorted(runs), ["uc4-noraw-eps0.01", "uc4-noraw-eps0.01-max_p99-0.48"])
            self.assertEqual([runs[r]["rule_parameters"]["max_p99"] for r in sorted(runs)], [0.5, 0.48])
            self.assertLess(runs["uc4-noraw-eps0.01"]["fidelity"]["cloudwatch"]["agreement"], 1)
            self.assertEqual(runs["uc4-noraw-eps0.01-max_p99-0.48"]["fidelity"]["cloudwatch"]["agreement"], 1)
            for refused in ("no_such_name=1", "max_p99=x", "aws_waf_requests=3"):
                with self.assertRaises(SystemExit):
                    apply_rules.main([root, "--grafana-data", data, "--rule-parameter", refused])

    def test_a_directory_without_records_is_refused(self):
        with tempfile.TemporaryDirectory() as root, self.assertRaises(SystemExit), mock.patch("sys.stderr"):
            apply_rules.main([root, "--grafana-data", root])

    def test_the_in_process_runner_saves_each_arms_answers_and_record_then_applies_the_rules(self):
        def run_binary(asapbench, spec, out, flags, includes_bound_queries=None):
            document = canary_document(EXACT) if "--exact" not in flags else canary_document(APPROX, EXACT)
            document["process"] = {"cpu_seconds": 1.0}
            if includes_bound_queries is not None:
                document["process"]["includes_bound_queries"] = includes_bound_queries
            with open(out, "w") as f:
                json.dump(document, f)
            return document

        with tempfile.TemporaryDirectory() as root, mock.patch("sys.stderr"), \
                mock.patch.object(run_use_case, "run_binary", run_binary):
            runs, data = os.path.join(root, "runs"), os.path.join(root, "data")
            run_use_case.main(["4", "--arm", "noraw-eps0.01", "--policy", "plain", "--runs-root", runs,
                               "--grafana-data", data])
            with open(os.path.join(runs, "rules", "uc4-noraw-eps0.01.json")) as f:
                record = json.load(f)
            self.assertEqual((record["exact"], record["approx"], record["policies"]),
                             ("uc4-exact.json", "uc4-noraw-eps0.01.json", ["plain"]))
            index = read_index(data)
            self.assertEqual([e["run_id"] for e in index], ["uc4-noraw-eps0.01"])
            self.assertEqual(index[0]["details"]["process"]["approx"],
                             {"cpu_seconds": 1.0, "includes_bound_queries": False})


class SystemsRowsTest(unittest.TestCase):
    def test_a_run_where_every_query_failed_writes_its_failures(self):
        answer = {"time": 60000, "series": {}, "value": 1.0}
        exact = {"use_case": "uc", "queries": [{"id": "a", "unit": "s", "failed": "the job failed: query a: 422",
                                                "failed_evaluations": 1, "costs": []},
                                               {"id": "b", "unit": "s", "failed": "the job failed: query b: 422",
                                                "failed_evaluations": 1, "costs": []}]}
        approx = {"queries": [{"id": "a", "answers": [answer], "costs": [{"time": 60000, "series_returned": 1}]},
                              {"id": "b", "answers": [answer], "costs": [{"time": 60000, "series_returned": 1}]}]}
        case = {"signal": lambda query: "s", "split": {}}
        details = {"failed": {"a": "VictoriaMetrics failed while running: the job failed: query a: 422",
                              "b": "VictoriaMetrics failed while running: the job failed: query b: 422"}}
        with tempfile.TemporaryDirectory() as data, mock.patch("sys.stderr"):
            apply_rules.write_systems_arm(data, case, "r", exact, approx, {}, details, {"start_ms": 0},
                                          "ASAPQuery-backend")
            with open(os.path.join(data, "runs", "index.json")) as f:
                self.assertEqual(json.load(f)[0]["details"]["failed"], details["failed"])
            with open(os.path.join(data, "runs", "r", "low_level.json")) as f:
                self.assertEqual([(r["labels"]["query"], r["labels"]["arm"], r["metric"], r["value"])
                                  for r in json.load(f)],
                                 [("a", "exact", "failed_evaluations", 1), ("b", "exact", "failed_evaluations", 1)])

    def test_a_failed_query_is_neither_scored_nor_dropped_from_the_run(self):
        answer = {"time": 60000, "series": {}, "value": 1.0}
        exact = {"use_case": "uc", "queries": [{"id": "a", "unit": "s", "answers": [answer], "costs": []},
                                               {"id": "b", "unit": "s", "answers": [answer], "costs": []}]}
        approx = {"queries": [{"id": "a", "answers": [answer], "costs": []},
                              {"id": "b", "failed": "the job failed: query b: 422", "costs": []}]}
        case = {"signal": lambda query: "s", "split": {},
                "derive": lambda *a: self.fail("decisions derived without query b")}
        with tempfile.TemporaryDirectory() as data, mock.patch("sys.stderr"):
            apply_rules.write_systems_arm(data, case, "r", exact, approx, {}, {"failed": {"b": "x"}}, {},
                                          "ASAPQuery-backend")
            with open(os.path.join(data, "runs", "index.json")) as f:
                self.assertEqual(json.load(f)[0]["details"], {"failed": {"b": "x"}})
            with open(os.path.join(data, "runs", "r", "query_result.json")) as f:
                self.assertEqual({r["labels"]["query"] for r in json.load(f)}, {"a"})


if __name__ == "__main__":
    unittest.main()


class MeasurementOfTest(unittest.TestCase):
    def test_the_jobs_of_every_evaluation_are_summed_up(self):
        job = {"core": 7, "runs": 5, "busy_before": 0.01, "busy_after": 0.08, "marks": []}
        single = {"core": 7, "runs": 1, "busy_before": 0.02, "busy_after": 0.03, "marks": ["BusyAfter 0.300"]}
        document = {"queries": [{"costs": [{"refresh_job": single, "query_job": job}]},
                                {"costs": [{"query_job": job}]}]}
        self.assertEqual(measurement_of(document),
                         {"cores": [7], "query runs": 5, "largest core busy fraction": 0.08,
                          "marks": ["BusyAfter 0.300"]})
        self.assertIsNone(measurement_of({"queries": [{"costs": [{}]}]}))
